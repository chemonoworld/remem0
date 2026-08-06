#![cfg(unix)]

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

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
            "rem-conflict-batch-snapshot-{name}-{}-{nonce}",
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
            "https://github.com/example/rem-conflict-batch-snapshot-test.git",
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

    fn rem_err(&self, args: &[&str]) -> String {
        let output = self.rem(args);
        assert!(
            !output.status.success(),
            "command unexpectedly succeeded: {args:?}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        String::from_utf8_lossy(&output.stderr).to_string()
    }

    fn review_in_pty(&self, batch_id: &str, revisit: Option<&str>, choices: &[&str]) -> Output {
        // util-linux `script` gives both child streams a genuine terminal. Quoted
        // environment variables keep content-addressed selectors out of the shell source.
        let command = if revisit.is_some() {
            "exec \"$REM_BATCH_BIN\" --color never conflict batch review \"$BATCH_ID\" --reviewer snapshot-human --revisit \"$REVISIT\""
        } else {
            "exec \"$REM_BATCH_BIN\" --color never conflict batch review \"$BATCH_ID\" --reviewer snapshot-human"
        };
        let mut child = Command::new("script")
            .args([
                "--quiet",
                "--return",
                "--echo",
                "never",
                "--command",
                command,
                "/dev/null",
            ])
            .env("REM_HOME", &self.rem_home)
            .env("REM_BATCH_BIN", env!("CARGO_BIN_EXE_rem"))
            .env("BATCH_ID", batch_id)
            .env("REVISIT", revisit.unwrap_or_default())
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
        {
            let stdin = child.stdin.as_mut().unwrap();
            for choice in choices {
                writeln!(stdin, "{choice}").unwrap();
            }
        }
        drop(child.stdin.take());
        child.wait_with_output().unwrap()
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

    fn assert_git_clean(&self) {
        assert_eq!(self.git_ok(&["status", "--short"]), "");
    }

    fn find_memory_path(&self, memory_id: &str) -> PathBuf {
        for root in [self.vault.join("memories"), self.vault.join("archive")] {
            let mut pending = vec![root];
            while let Some(directory) = pending.pop() {
                for entry in fs::read_dir(&directory).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        pending.push(path);
                    } else if path.file_name().and_then(|name| name.to_str())
                        == Some(&format!("{memory_id}.md"))
                    {
                        return path;
                    }
                }
            }
        }
        panic!("memory {memory_id} has no canonical Markdown source");
    }

    fn snapshot(&self) -> VaultSnapshot {
        VaultSnapshot {
            head: self.head(),
            git_status: self.git_ok(&["status", "--porcelain=v1", "--untracked-files=all"]),
            index: fs::read(self.vault.join(".rem/cache/index.sqlite")).unwrap(),
            ledger: snapshot_tree(&self.vault.join("conflicts")),
            memories: snapshot_tree(&self.vault.join("memories")),
            archive: snapshot_tree(&self.vault.join("archive")),
            transactions: snapshot_tree(&self.vault.join(".rem/tx")),
        }
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct VaultSnapshot {
    head: String,
    git_status: String,
    index: Vec<u8>,
    ledger: BTreeMap<PathBuf, Vec<u8>>,
    memories: BTreeMap<PathBuf, Vec<u8>>,
    archive: BTreeMap<PathBuf, Vec<u8>>,
    transactions: BTreeMap<PathBuf, Vec<u8>>,
}

impl VaultSnapshot {
    fn assert_unchanged(&self, project: &TempProject, action: &str) {
        let after = project.snapshot();
        assert_eq!(after.head, self.head, "{action} changed HEAD");
        assert_eq!(
            after.git_status, self.git_status,
            "{action} changed Git worktree/index state"
        );
        assert_eq!(
            after.index, self.index,
            "{action} changed canonical index bytes"
        );
        assert_eq!(after.ledger, self.ledger, "{action} changed ledger bytes");
        assert_eq!(
            after.memories, self.memories,
            "{action} changed memory bytes"
        );
        assert_eq!(
            after.archive, self.archive,
            "{action} changed archive bytes"
        );
        assert_eq!(
            after.transactions, self.transactions,
            "{action} left transaction residue"
        );
    }
}

#[test]
fn unrelated_conflict_after_snapshot_stays_in_the_next_queue_and_does_not_block_apply() {
    if !pty_driver_is_available() {
        eprintln!("skipping snapshot edge test because util-linux script is unavailable");
        return;
    }

    let project = TempProject::new("unrelated-next-queue");
    project.init();

    let first_body = "# Frozen duplicate\nThis pair belongs to the first batch.";
    let first_a = added_id(&project.rem_ok(&["add", "--short", first_body]));
    let first_b = added_id(&project.rem_ok(&["add", "--short", first_body]));
    let first_conflict = only_conflict_id(&project.rem_ok(&["conflict", "list"]));
    let first_batch =
        created_batch_id(&project.rem_ok(&["conflict", "batch", "create", "--all-open"]));

    let later_body = "# Later duplicate\nThis pair must remain queued independently.";
    let later_a = added_id(&project.rem_ok(&["add", "--short", later_body]));
    let later_b = added_id(&project.rem_ok(&["add", "--short", later_body]));
    let open = conflict_ids(&project.rem_ok(&["conflict", "list"]));
    assert_eq!(open.len(), 2, "unexpected open conflicts: {open:?}");
    let later_conflict = open
        .iter()
        .find(|conflict_id| **conflict_id != first_conflict)
        .unwrap()
        .clone();

    let status = project.rem_ok(&["conflict", "batch", "status", &first_batch]);
    assert!(status.contains(&first_conflict), "{status}");
    assert!(!status.contains("\tstale\t"), "{status}");
    assert!(!status.contains(&later_conflict), "{status}");

    let reviewed = project.review_in_pty(&first_batch, None, &["keep-both"]);
    assert_command_succeeded(&reviewed, "review frozen unrelated batch");
    let plan = project.rem_ok(&["conflict", "batch", "plan", &first_batch]);
    assert!(plan.contains("items: 1"), "{plan}");
    assert!(plan.contains(&first_conflict), "{plan}");
    assert!(!plan.contains(&later_conflict), "{plan}");
    let digest = scalar(&plan, "review_digest");

    let applied = project.rem_ok(&[
        "conflict",
        "batch",
        "apply",
        &first_batch,
        "--approve",
        &digest,
        "--approver",
        "snapshot-approver",
    ]);
    assert!(
        applied.contains(&format!("applied {first_batch}")),
        "{applied}"
    );
    assert!(applied.contains("keep_both=1"), "{applied}");

    let still_open = project.rem_ok(&["conflict", "list"]);
    assert!(still_open.contains(&later_conflict), "{still_open}");
    assert!(!still_open.contains(&first_conflict), "{still_open}");
    let all = project.rem_ok(&["conflict", "list", "--all"]);
    assert!(
        all.contains(&format!("{first_conflict}\taccepted\t")),
        "{all}"
    );
    assert!(all.contains(&format!("{later_conflict}\topen\t")), "{all}");

    let next = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
    let next_batch = created_batch_id(&next);
    assert_ne!(next_batch, first_batch);
    assert!(next.contains("items=1"), "{next}");
    let next_status = project.rem_ok(&["conflict", "batch", "status", &next_batch]);
    assert!(next_status.contains(&later_conflict), "{next_status}");
    assert!(!next_status.contains(&first_conflict), "{next_status}");

    for memory_id in [first_a, first_b, later_a, later_b] {
        assert!(
            project
                .rem_ok(&["show", &memory_id])
                .contains(&format!("id: {memory_id}"))
        );
    }
    project.assert_git_clean();
}

#[test]
fn tagged_third_member_changes_evidence_and_stales_a_ready_batch_without_writes() {
    if !pty_driver_is_available() {
        eprintln!("skipping snapshot edge test because util-linux script is unavailable");
        return;
    }

    let project = TempProject::new("tagged-third-member");
    project.init();
    let body = "# Three-way duplicate\nA late member must invalidate frozen evidence.";
    project.rem_ok(&["add", "--short", body]);
    project.rem_ok(&["add", "--short", body]);
    let conflict_id = only_conflict_id(&project.rem_ok(&["conflict", "list"]));
    let evidence_before = scalar(
        &project.rem_ok(&["conflict", "show", &conflict_id]),
        "evidence_hash",
    );
    let (batch_id, digest) = create_ready_batch(&project);

    let third =
        added_id(&project.rem_ok(&["add", "--short", "--tag", "late-tag-only-metadata", body]));
    let current = project.rem_ok(&["conflict", "show", &conflict_id]);
    assert!(
        current.contains(&format!("memory_id: {third}")),
        "{current}"
    );
    assert_ne!(scalar(&current, "evidence_hash"), evidence_before);

    assert_stale_commands_are_read_only(&project, &batch_id, &digest, "evidence changed");
}

#[test]
fn tag_overridden_superseding_member_stales_frozen_membership_without_writes() {
    if !pty_driver_is_available() {
        eprintln!("skipping snapshot edge test because util-linux script is unavailable");
        return;
    }

    let project = TempProject::new("tagged-replacement-member");
    project.init();
    let body = "# Stable canonical body\nOnly a new tagged member may replace one source.";
    let replaced = added_id(&project.rem_ok(&["add", "--short", body]));
    let peer = added_id(&project.rem_ok(&["add", "--short", body]));
    let conflict_id = only_conflict_id(&project.rem_ok(&["conflict", "list"]));
    let evidence_before = scalar(
        &project.rem_ok(&["conflict", "show", &conflict_id]),
        "evidence_hash",
    );
    let (batch_id, digest) = create_ready_batch(&project);

    let superseded = project.rem_ok(&[
        "supersede",
        "--tag",
        "replacement-metadata",
        &replaced,
        body,
    ]);
    let replacement = superseded.split_whitespace().last().unwrap().to_string();
    let current = project.rem_ok(&["conflict", "show", &conflict_id]);
    assert!(current.contains(&format!("memory_id: {peer}")), "{current}");
    assert!(
        current.contains(&format!("memory_id: {replacement}")),
        "{current}"
    );
    assert!(
        !current.contains(&format!("memory_id: {replaced}")),
        "{current}"
    );
    assert_ne!(scalar(&current, "evidence_hash"), evidence_before);
    assert!(
        project
            .rem_ok(&["show", &replaced])
            .contains("status: superseded")
    );

    assert_stale_commands_are_read_only(&project, &batch_id, &digest, "evidence changed");
}

#[test]
fn disappeared_conflict_is_obsolete_and_stale_without_losing_archived_source_bytes() {
    if !pty_driver_is_available() {
        eprintln!("skipping snapshot edge test because util-linux script is unavailable");
        return;
    }

    let project = TempProject::new("disappeared-conflict");
    project.init();
    let body = "# Obsolete duplicate\nArchiving one side removes the current conflict.";
    let archived = added_id(&project.rem_ok(&["add", "--short", body]));
    let active = added_id(&project.rem_ok(&["add", "--short", body]));
    let conflict_id = only_conflict_id(&project.rem_ok(&["conflict", "list"]));
    let (batch_id, digest) = create_ready_batch(&project);

    project.rem_ok(&["delete", &archived]);
    assert!(project.rem_ok(&["conflict", "list"]).trim().is_empty());
    assert!(
        project
            .rem_ok(&["show", &archived])
            .contains("status: archived")
    );
    assert!(
        project
            .rem_ok(&["show", &active])
            .contains("status: active")
    );
    assert!(
        project
            .vault
            .join("archive")
            .read_dir()
            .unwrap()
            .any(|entry| entry.unwrap().path().ends_with(format!("{archived}.md")))
    );

    assert_stale_commands_are_read_only(&project, &batch_id, &digest, "no longer present");
    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    assert!(status.contains(&conflict_id), "{status}");
}

#[test]
fn ambiguous_revisit_selector_is_rejected_before_any_human_decision_is_written() {
    if !pty_driver_is_available() {
        eprintln!("skipping snapshot edge test because util-linux script is unavailable");
        return;
    }

    let project = TempProject::new("ambiguous-revisit");
    project.init();
    let first = "# First ambiguity\nTwo copies.";
    let second = "# Second ambiguity\nTwo other copies.";
    project.rem_ok(&["add", "--short", first]);
    project.rem_ok(&["add", "--short", first]);
    project.rem_ok(&["add", "--short", second]);
    project.rem_ok(&["add", "--short", second]);
    assert_eq!(
        conflict_ids(&project.rem_ok(&["conflict", "list"])).len(),
        2
    );
    let batch_id =
        created_batch_id(&project.rem_ok(&["conflict", "batch", "create", "--all-open"]));
    let baseline = project.snapshot();

    let output = project.review_in_pty(&batch_id, Some("conflict-"), &[]);
    assert!(
        !output.status.success(),
        "ambiguous selector unexpectedly succeeded"
    );
    let combined = combined_output(&output);
    assert!(
        combined.contains("ambiguous across 2 batch conflicts"),
        "{combined}"
    );
    baseline.assert_unchanged(&project, "ambiguous revisit rejection");

    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    assert_eq!(status.matches("\tunreviewed\t").count(), 2, "{status}");
    assert!(status.contains("ready: false"), "{status}");
}

#[test]
fn direct_tag_only_source_drift_is_reported_as_stale_and_never_mutated_by_batch_commands() {
    if !pty_driver_is_available() {
        eprintln!("skipping snapshot edge test because util-linux script is unavailable");
        return;
    }

    let project = TempProject::new("direct-tag-only-drift");
    project.init();
    let body = "# Tag-only drift\nThe canonical body and source identity remain unchanged.";
    let changed = added_id(&project.rem_ok(&["add", "--short", body]));
    project.rem_ok(&["add", "--short", body]);
    let (batch_id, digest) = create_ready_batch(&project);

    // Simulate another Git-aware writer changing only a tag after this batch snapshot.
    // This is deliberately outside `rem`: the stale guard must remain correct when a
    // concurrently committed vault edit is discovered on the next read.
    let source_path = project.find_memory_path(&changed);
    let source_before = fs::read_to_string(&source_path).unwrap();
    assert_eq!(
        source_before.matches("tags: []").count(),
        1,
        "{source_before}"
    );
    fs::write(
        &source_path,
        source_before.replacen("tags: []", "tags: [external-tag-only]", 1),
    )
    .unwrap();
    let relative = source_path
        .strip_prefix(&project.vault)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    project.git_ok(&["add", "--", &relative]);
    project.git_ok(&["commit", "-m", "fixture: external tag-only source drift"]);
    project.assert_git_clean();

    assert_stale_commands_are_read_only(&project, &batch_id, &digest, "evidence changed");
}

fn create_ready_batch(project: &TempProject) -> (String, String) {
    let batch_id =
        created_batch_id(&project.rem_ok(&["conflict", "batch", "create", "--all-open"]));
    let reviewed = project.review_in_pty(&batch_id, None, &["keep-both"]);
    assert_command_succeeded(&reviewed, "human review");
    let plan = project.rem_ok(&["conflict", "batch", "plan", &batch_id]);
    assert!(plan.contains("items: 1"), "{plan}");
    let digest = scalar(&plan, "review_digest");
    (batch_id, digest)
}

fn assert_stale_commands_are_read_only(
    project: &TempProject,
    batch_id: &str,
    frozen_digest: &str,
    expected_detail: &str,
) {
    let baseline = project.snapshot();

    let status_output = project.rem(&["conflict", "batch", "status", batch_id]);
    baseline.assert_unchanged(project, "stale status");
    assert!(
        status_output.status.success(),
        "stale status must remain inspectable\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&status_output.stdout),
        String::from_utf8_lossy(&status_output.stderr)
    );
    let status = String::from_utf8(status_output.stdout).unwrap();
    assert!(status.contains("\tstale\t"), "{status}");
    assert!(status.contains("ready: false"), "{status}");
    assert!(status.contains("review_digest: -"), "{status}");

    let plan_error = project.rem_err(&["conflict", "batch", "plan", batch_id]);
    baseline.assert_unchanged(project, "stale plan rejection");
    assert!(plan_error.contains("stale"), "{plan_error}");
    assert!(plan_error.contains(expected_detail), "{plan_error}");

    let apply_error = project.rem_err(&[
        "conflict",
        "batch",
        "apply",
        batch_id,
        "--approve",
        frozen_digest,
        "--approver",
        "snapshot-attacker",
    ]);
    baseline.assert_unchanged(project, "stale apply rejection");
    assert!(apply_error.contains("stale"), "{apply_error}");
    assert!(apply_error.contains(expected_detail), "{apply_error}");
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut snapshot = BTreeMap::new();
    if !root.exists() {
        return snapshot;
    }
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            assert!(
                !metadata.file_type().is_symlink(),
                "unexpected symlink: {path:?}"
            );
            if metadata.is_dir() {
                pending.push(path);
            } else if metadata.is_file() {
                snapshot.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }
    snapshot
}

fn pty_driver_is_available() -> bool {
    Command::new("script")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn assert_command_succeeded(output: &Output, action: &str) {
    assert!(
        output.status.success(),
        "{action} failed:\n{}",
        combined_output(output)
    );
}

fn combined_output(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn added_id(output: &str) -> String {
    output.split_whitespace().last().unwrap().to_string()
}

fn conflict_ids(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| line.split('\t').next())
        .filter(|value| value.starts_with("conflict-"))
        .map(str::to_string)
        .collect()
}

fn only_conflict_id(output: &str) -> String {
    let ids = conflict_ids(output);
    assert_eq!(ids.len(), 1, "expected exactly one conflict in {output:?}");
    ids[0].clone()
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
