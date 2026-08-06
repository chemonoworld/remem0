#![cfg(unix)]

use std::{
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
            "rem-conflict-batch-tty-{name}-{}-{nonce}",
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
            "https://github.com/example/rem-conflict-batch-tty-test.git",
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

    fn review_in_pty(&self, batch_id: &str, choices: &[String]) -> Output {
        self.review_in_pty_with_revisit(batch_id, None, choices)
    }

    fn review_in_pty_with_revisit(
        &self,
        batch_id: &str,
        revisit: Option<&str>,
        choices: &[String],
    ) -> Output {
        // util-linux `script` places both child streams on a real pseudo-terminal.
        // Preloaded lines remain queued by the terminal until each explicit prompt reads one.
        let command = if revisit.is_some() {
            "exec \"$REM_BATCH_BIN\" --color never conflict batch review \"$BATCH_ID\" --reviewer fixture-human --revisit \"$REVISIT\""
        } else {
            "exec \"$REM_BATCH_BIN\" --color never conflict batch review \"$BATCH_ID\" --reviewer fixture-human"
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

    fn commit_count(&self) -> usize {
        self.git_ok(&["rev-list", "--count", "HEAD"])
            .trim()
            .parse()
            .unwrap()
    }

    fn git_commit_all(&self, message: &str) {
        self.git_ok(&["add", "--all", "--"]);
        self.git_ok(&[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            message,
        ]);
    }

    fn assert_git_clean(&self) {
        assert_eq!(self.git_ok(&["status", "--short"]), "");
    }

    fn assert_no_pending_transaction(&self) {
        let tx_dir = self.vault.join(".rem/tx");
        let entries = fs::read_dir(&tx_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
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

struct CommandFailureSnapshot {
    head: String,
    index: Vec<u8>,
    sources: Vec<(PathBuf, Vec<u8>)>,
    ledger: Vec<(PathBuf, Vec<u8>)>,
    git_status: String,
}

impl CommandFailureSnapshot {
    fn capture(project: &TempProject) -> Self {
        let mut sources = snapshot_regular_tree(&project.vault.join("memories"));
        sources.extend(snapshot_regular_tree(&project.vault.join("archive")));
        sources.sort_by(|left, right| left.0.cmp(&right.0));
        Self {
            head: project.head(),
            index: fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
            sources,
            ledger: snapshot_regular_tree(&project.vault.join("conflicts")),
            git_status: project.git_ok(&["status", "--short"]),
        }
    }

    fn assert_unchanged(&self, project: &TempProject, action: &str) {
        let after = Self::capture(project);
        assert_eq!(after.head, self.head, "{action} changed HEAD");
        assert_eq!(after.index, self.index, "{action} changed the main index");
        assert_eq!(after.sources, self.sources, "{action} changed source bytes");
        assert_eq!(after.ledger, self.ledger, "{action} changed ledger bytes");
        assert_eq!(
            after.git_status, self.git_status,
            "{action} changed Git status"
        );
        project.assert_git_clean();
        project.assert_no_pending_transaction();
    }
}

#[test]
fn human_reviews_each_item_then_one_digest_applies_once_and_preserves_sources() {
    if !pty_driver_is_available() {
        eprintln!("skipping conflict batch PTY test because util-linux script is not installed");
        return;
    }

    let project = TempProject::new("review-apply");
    project.init();

    let duplicate_body = "# Shared recovery note\nKeep the original recovery procedure.";
    let duplicate_winner = added_id(&project.rem_ok(&["add", "--short", duplicate_body]));
    let duplicate_loser = added_id(&project.rem_ok(&["add", "--short", duplicate_body]));
    let old_memory = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Editor preference 2024\n@fact User | PREFERS | Vim | valid_from=2024-01-01",
    ]));
    let current_memory = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Editor preference 2025\n@fact User | PREFERS | Helix | valid_from=2025-01-01",
    ]));
    let old_source_path = project
        .vault
        .join("memories/long")
        .join(format!("{old_memory}.md"));
    let original_old_source = fs::read_to_string(&old_source_path).unwrap();

    let listed = project.rem_ok(&["conflict", "list"]);
    let duplicate_conflict = conflict_id_for_kind(&listed, "exact-active-duplicate");
    let temporal_conflict = conflict_id_for_kind(&listed, "exclusive-current-conflict");
    assert_ne!(duplicate_conflict, temporal_conflict);

    let duplicate_evidence = project.rem_ok(&["conflict", "show", &duplicate_conflict]);
    assert!(duplicate_evidence.contains(&format!("memory_id: {duplicate_winner}")));
    assert!(duplicate_evidence.contains(&format!("memory_id: {duplicate_loser}")));
    let temporal_evidence = project.rem_ok(&["conflict", "show", &temporal_conflict]);
    let current_fact = fact_id_for_object(&temporal_evidence, "Helix");
    assert!(temporal_evidence.contains(&format!("memory_id: {old_memory}")));
    assert!(temporal_evidence.contains(&format!("memory_id: {current_memory}")));

    let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
    let batch_id = created_batch_id(&created);
    assert!(
        created.contains("items=2"),
        "unexpected create output: {created}"
    );

    // Only one item receives an advisory recommendation. The other item is therefore
    // a human-only review, and the recommended item is deliberately overridden below.
    let recommendation_path = project.root.join("partial-recommendations.toml");
    fs::write(
        &recommendation_path,
        format!(
            "version = 1\nbatch_id = \"{batch_id}\"\nrecommended_by = \"fixture-llm\"\n\n[[recommendations]]\nconflict_id = \"{duplicate_conflict}\"\nevidence_hash = \"{}\"\ndecision = \"keep-both\"\nreason = \"advisory recommendation that the human will override\"\nrisk = \"uncertain\"\n",
            scalar(&duplicate_evidence, "evidence_hash")
        ),
    )
    .unwrap();
    let recommended = project.rem_ok(&[
        "conflict",
        "batch",
        "recommend",
        &batch_id,
        "--file",
        recommendation_path.to_str().unwrap(),
    ]);
    assert!(recommended.contains("items=1"), "{recommended}");

    // Advisory uncertainty raises review priority without changing the intrinsic risk.
    // The duplicate is therefore prompted before the normal temporal conflict.
    let choices = vec![
        format!("keep {duplicate_winner}"),
        format!("historical {current_fact} 2025-01-01"),
    ];
    let reviewed = project.review_in_pty(&batch_id, &choices);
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
    assert!(reviewed_output.contains("decisions=2"), "{reviewed_output}");

    let item_dir = project
        .vault
        .join("conflicts/batches")
        .join(&batch_id)
        .join("items");
    let duplicate_item =
        fs::read_to_string(item_dir.join(format!("{duplicate_conflict}.md"))).unwrap();
    assert!(duplicate_item.contains("recommended_decision: keep-both"));
    assert!(duplicate_item.contains("recommended_by: fixture-llm"));
    assert!(duplicate_item.contains("risk: normal"));
    assert!(duplicate_item.contains("recommended_risk: uncertain"));
    assert!(duplicate_item.contains("decision: keep-memory"));
    assert!(duplicate_item.contains(&format!("keep: {duplicate_winner}")));
    assert!(duplicate_item.contains("human_decided_by: fixture-human"));
    let temporal_item =
        fs::read_to_string(item_dir.join(format!("{temporal_conflict}.md"))).unwrap();
    assert!(temporal_item.contains("recommended_decision: null"));
    assert!(temporal_item.contains("decision: mark-historical"));
    assert!(temporal_item.contains(&format!("keep: {current_fact}")));
    assert!(temporal_item.contains("human_decided_by: fixture-human"));

    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    assert!(status.contains("state: draft"), "{status}");
    assert!(status.contains("ready: true"), "{status}");
    assert_eq!(status.matches("\thuman-decided\t").count(), 2, "{status}");
    assert_eq!(status.matches("\tuncertain\t").count(), 1, "{status}");
    let digest = scalar(&status, "review_digest");
    assert_strong_digest(&digest, "review");
    let first_plan = project.rem_ok(&["conflict", "batch", "plan", &batch_id]);
    let second_plan = project.rem_ok(&["conflict", "batch", "plan", &batch_id]);
    assert_eq!(scalar(&first_plan, "review_digest"), digest);
    assert_eq!(scalar(&second_plan, "review_digest"), digest);
    assert!(first_plan.contains("items: 2"), "{first_plan}");

    let history_dir = project.vault.join("conflicts/history");
    assert_eq!(markdown_file_count_recursive(&history_dir), 5);

    // Deferring a revisit is cancellation, not a new human decision. It leaves the
    // prior decision, revision, history, and approval digest byte-for-byte stable.
    let duplicate_item_before_defer =
        fs::read_to_string(item_dir.join(format!("{duplicate_conflict}.md"))).unwrap();
    assert!(duplicate_item_before_defer.contains("human_revision: 1"));
    let head_before_defer = project.head();
    let deferred = project.review_in_pty_with_revisit(
        &batch_id,
        Some(&duplicate_conflict),
        &["defer".to_string()],
    );
    assert!(
        deferred.status.success(),
        "PTY revisit defer failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&deferred.stdout),
        String::from_utf8_lossy(&deferred.stderr)
    );
    let deferred_output = String::from_utf8_lossy(&deferred.stdout);
    assert!(
        deferred_output.contains("revisiting-human-decision"),
        "{deferred_output}"
    );
    assert!(
        deferred_output.contains("revisit cancelled; the prior human decision remains"),
        "{deferred_output}"
    );
    assert!(deferred_output.contains("decisions=0"), "{deferred_output}");
    assert_eq!(
        fs::read_to_string(item_dir.join(format!("{duplicate_conflict}.md"))).unwrap(),
        duplicate_item_before_defer
    );
    assert_eq!(
        scalar(
            &project.rem_ok(&["conflict", "batch", "status", &batch_id]),
            "review_digest"
        ),
        digest
    );
    assert_eq!(markdown_file_count_recursive(&history_dir), 5);
    assert_eq!(project.head(), head_before_defer);
    project.assert_git_clean();
    project.assert_no_pending_transaction();

    // A deliberate revisit replaces the current decision while retaining revision 1
    // in append-only history. This must invalidate the digest reviewed above.
    let revisited = project.review_in_pty_with_revisit(
        &batch_id,
        Some(&duplicate_conflict),
        &["keep-both".to_string()],
    );
    assert!(
        revisited.status.success(),
        "PTY revisit failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&revisited.stdout),
        String::from_utf8_lossy(&revisited.stderr)
    );
    let revisited_output = String::from_utf8_lossy(&revisited.stdout);
    assert!(
        revisited_output.contains("revisiting-human-decision"),
        "{revisited_output}"
    );
    assert!(
        revisited_output.contains("decisions=1"),
        "{revisited_output}"
    );
    let duplicate_item =
        fs::read_to_string(item_dir.join(format!("{duplicate_conflict}.md"))).unwrap();
    assert!(duplicate_item.contains("decision: keep-both"));
    assert!(duplicate_item.contains("keep: null"));
    assert!(duplicate_item.contains("human_revision: 2"));

    let duplicate_history = markdown_documents(&history_dir.join(&duplicate_conflict));
    let human_history = duplicate_history
        .iter()
        .filter(|document| document.contains("event: human-decided"))
        .collect::<Vec<_>>();
    assert_eq!(human_history.len(), 2, "{duplicate_history:#?}");
    assert!(human_history.iter().any(|document| {
        document.contains("human_revision: 1")
            && document.contains("decision: keep-memory")
            && document.contains(&format!("keep: {duplicate_winner}"))
    }));
    assert!(human_history.iter().any(|document| {
        document.contains("human_revision: 2")
            && document.contains("decision: keep-both")
            && document.contains("keep: null")
    }));

    let revised_status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    let revised_digest = scalar(&revised_status, "review_digest");
    assert_strong_digest(&revised_digest, "review");
    assert_ne!(revised_digest, digest);
    assert_eq!(markdown_file_count_recursive(&history_dir), 6);

    let history_before_bad_approval = markdown_file_count_recursive(&history_dir);
    assert_eq!(history_before_bad_approval, 6);
    let head_before_bad_approval = project.head();
    let commits_before_bad_approval = project.commit_count();
    let rejected = project.rem_err(&[
        "conflict",
        "batch",
        "apply",
        &batch_id,
        "--approve",
        &digest,
        "--approver",
        "fixture-approver",
    ]);
    assert!(rejected.contains("review digest mismatch"), "{rejected}");
    assert!(rejected.contains(&revised_digest), "{rejected}");
    assert_eq!(project.head(), head_before_bad_approval);
    assert_eq!(project.commit_count(), commits_before_bad_approval);
    assert_eq!(
        markdown_file_count_recursive(&history_dir),
        history_before_bad_approval
    );
    project.assert_git_clean();
    project.assert_no_pending_transaction();

    let head_before_apply = project.head();
    let commits_before_apply = project.commit_count();
    let applied = project.rem_ok(&[
        "conflict",
        "batch",
        "apply",
        &batch_id,
        "--approve",
        &revised_digest,
        "--approver",
        "fixture-approver",
    ]);
    assert!(
        applied.contains(&format!("applied {batch_id}")),
        "{applied}"
    );
    assert!(
        applied.contains(&format!("review_digest={revised_digest}")),
        "{applied}"
    );
    assert!(applied.contains("resolved=1"), "{applied}");
    assert!(applied.contains("keep_both=1"), "{applied}");
    assert_ne!(project.head(), head_before_apply);
    assert_eq!(project.commit_count(), commits_before_apply + 1);
    assert_eq!(
        project.git_ok(&["log", "-1", "--pretty=%s"]).trim(),
        format!("rem: apply conflict batch {batch_id}")
    );
    let commit_body = project.git_ok(&["log", "-1", "--pretty=%B"]);
    assert_eq!(
        commit_body
            .lines()
            .filter(|line| line.starts_with("Rem-Transaction: tx-"))
            .count(),
        1,
        "apply commit did not identify exactly one transaction:\n{commit_body}"
    );
    assert_eq!(markdown_file_count_recursive(&history_dir), 8);
    project.assert_git_clean();
    project.assert_no_pending_transaction();

    let active = project.rem_ok(&["list"]);
    assert!(active.contains(&duplicate_winner));
    assert!(active.contains(&duplicate_loser));
    let including_archived = project.rem_ok(&["list", "--all"]);
    for id in [
        &duplicate_winner,
        &duplicate_loser,
        &old_memory,
        &current_memory,
    ] {
        assert!(
            including_archived.contains(id),
            "missing {id} in {including_archived}"
        );
    }
    let loser = project.rem_ok(&["show", &duplicate_loser]);
    assert!(loser.contains("status: active"), "{loser}");
    assert!(
        loser.contains("Keep the original recovery procedure."),
        "{loser}"
    );
    let winner = project.rem_ok(&["show", &duplicate_winner]);
    assert!(winner.contains("status: active"), "{winner}");
    assert!(
        winner.contains("Keep the original recovery procedure."),
        "{winner}"
    );

    let historical_source = project.rem_ok(&["show", &old_memory]);
    assert!(historical_source.contains("@fact User | PREFERS | Vim"));
    assert!(historical_source.contains("valid_from=2024-01-01"));
    assert!(
        historical_source.contains("expired_at=2025-01-01"),
        "{historical_source}"
    );
    let current_source = project.rem_ok(&["show", &current_memory]);
    assert!(current_source.contains("@fact User | PREFERS | Helix"));
    assert!(current_source.contains("valid_from=2025-01-01"));
    assert!(!current_source.contains("expired_at="), "{current_source}");
    let current_facts = project.rem_ok(&["facts", "--entity", "User"]);
    assert!(current_facts.contains("Helix"), "{current_facts}");
    assert!(!current_facts.contains("Vim"), "{current_facts}");
    let historical_facts = project.rem_ok(&["facts", "--entity", "User", "--at", "2024-06-01"]);
    assert!(historical_facts.contains("Vim"), "{historical_facts}");
    assert!(!historical_facts.contains("Helix"), "{historical_facts}");
    let all_facts = project.rem_ok(&["facts", "--entity", "User", "--all"]);
    assert!(all_facts.contains("Vim"), "{all_facts}");
    assert!(all_facts.contains("Helix"), "{all_facts}");
    assert!(project.rem_ok(&["conflict", "list"]).is_empty());
    let accepted_conflicts = project.rem_ok(&["conflict", "list", "--all"]);
    assert!(accepted_conflicts.contains(&duplicate_conflict));
    assert!(accepted_conflicts.contains("accepted"));
    let accepted_duplicate = project.rem_ok(&["conflict", "show", &duplicate_conflict]);
    assert!(accepted_duplicate.contains("status: accepted"));
    assert!(accepted_duplicate.contains("decision: keep-both"));

    let applied_status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    assert!(
        applied_status.contains("state: applied"),
        "{applied_status}"
    );
    assert!(applied_status.contains(&format!("review_digest: {revised_digest}")));
    assert_eq!(applied_status.matches("\tapplied\t").count(), 2);
    let history = project.rem_ok(&["conflict", "history"]);
    assert_eq!(history.matches("\tapplied\t").count(), 2, "{history}");

    let head_before_retry = project.head();
    let commits_before_retry = project.commit_count();
    let history_before_retry = markdown_file_count_recursive(&history_dir);
    let retry = project.rem_ok(&[
        "conflict",
        "batch",
        "apply",
        &batch_id,
        "--approve",
        &revised_digest,
        "--approver",
        "another-identity-does-not-reapply",
    ]);
    assert!(retry.contains(&format!("no-op {batch_id}")), "{retry}");
    assert!(
        retry.contains(&format!("review_digest={revised_digest}")),
        "{retry}"
    );
    assert_eq!(project.head(), head_before_retry);
    assert_eq!(project.commit_count(), commits_before_retry);
    assert_eq!(
        markdown_file_count_recursive(&history_dir),
        history_before_retry
    );
    project.assert_git_clean();
    project.assert_no_pending_transaction();

    // An applied digest is idempotent only while its real resolution outcome still
    // holds. Reverting an allowed pre-resolution body through raw Git must not turn
    // an exact-digest retry into a false no-op, and the main index must stay intact.
    let resolved_old_source = fs::read_to_string(&old_source_path).unwrap();
    assert_ne!(original_old_source, resolved_old_source);
    fs::write(&old_source_path, &original_old_source).unwrap();
    project.git_commit_all("adversarial: reopen applied temporal conflict");
    let reopened_head = project.head();
    let index_before_reopened_retry =
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();
    let reopened_retry = project.rem_err(&[
        "conflict",
        "batch",
        "apply",
        &batch_id,
        "--approve",
        &revised_digest,
        "--approver",
        "must-not-mask-reopened-outcome",
    ]);
    assert!(
        reopened_retry.contains("applied resolution") && reopened_retry.contains("no longer holds"),
        "{reopened_retry}"
    );
    assert_eq!(project.head(), reopened_head);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before_reopened_retry
    );
    assert_eq!(
        fs::read_to_string(&old_source_path).unwrap(),
        original_old_source
    );
    project.assert_git_clean();
    project.assert_no_pending_transaction();

    fs::write(&old_source_path, &resolved_old_source).unwrap();
    project.git_commit_all("adversarial: restore applied temporal outcome");
    project.rem_ok(&["rebuild"]);

    // Removing the keep-both acceptance with raw Git likewise invalidates the
    // applied outcome. Retry must fail closed without recreating the decision.
    let acceptance_path = project
        .vault
        .join("conflicts")
        .join(format!("{duplicate_conflict}.md"));
    assert!(acceptance_path.is_file());
    fs::remove_file(&acceptance_path).unwrap();
    project.git_commit_all("adversarial: remove applied keep-both acceptance");
    let missing_acceptance_head = project.head();
    let index_before_missing_acceptance_retry =
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();
    let missing_acceptance_retry = project.rem_err(&[
        "conflict",
        "batch",
        "apply",
        &batch_id,
        "--approve",
        &revised_digest,
        "--approver",
        "must-not-mask-missing-acceptance",
    ]);
    assert!(
        missing_acceptance_retry.contains("applied keep-both conflict")
            && missing_acceptance_retry.contains("exact accepted outcome"),
        "{missing_acceptance_retry}"
    );
    assert_eq!(project.head(), missing_acceptance_head);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before_missing_acceptance_retry
    );
    assert!(!acceptance_path.exists());
    project.assert_git_clean();
    project.assert_no_pending_transaction();
}

#[test]
fn applied_keep_memory_rejects_conflict_free_winner_loser_inversion_without_side_effects() {
    if !pty_driver_is_available() {
        eprintln!("skipping conflict batch PTY test because util-linux script is not installed");
        return;
    }

    let project = TempProject::new("applied-memory-inversion");
    project.init();

    let body =
        "# Durable recovery source\nBoth source records must survive an adversarial inversion.";
    let winner_id = added_id(&project.rem_ok(&["add", "--short", body]));
    let loser_id = added_id(&project.rem_ok(&["add", "--short", body]));
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
    let batch_id = created_batch_id(&created);
    assert!(created.contains("items=1"), "{created}");

    let reviewed = project.review_in_pty(&batch_id, &[format!("keep {winner_id}")]);
    assert_output_success(&reviewed, "keep-memory PTY review");
    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    let digest = scalar(&status, "review_digest");
    assert_strong_digest(&digest, "review");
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
    assert!(applied.contains("resolved=1"), "{applied}");
    assert!(project.rem_ok(&["conflict", "list"]).is_empty());

    let active_dir = project.vault.join("memories/short");
    let archive_dir = project.vault.join("archive");
    let winner_active = active_dir.join(format!("{winner_id}.md"));
    let loser_active = active_dir.join(format!("{loser_id}.md"));
    let winner_archive = archive_dir.join(format!("{winner_id}.md"));
    let loser_archive = archive_dir.join(format!("{loser_id}.md"));
    assert!(winner_active.is_file());
    assert!(!winner_archive.exists());
    assert!(!loser_active.exists());
    assert!(loser_archive.is_file());

    // Bypass rem exactly as a hostile Git-capable operator could: preserve both records
    // and their bodies, but invert which ID is active. This is conflict-free and must not
    // be mistaken for the approved keep-memory outcome merely because no conflict remains.
    let winner_raw = fs::read_to_string(&winner_active).unwrap();
    let loser_raw = fs::read_to_string(&loser_archive).unwrap();
    fs::rename(&winner_active, &winner_archive).unwrap();
    fs::rename(&loser_archive, &loser_active).unwrap();
    fs::write(
        &winner_archive,
        replace_frontmatter_scalar(&winner_raw, "status", "archived"),
    )
    .unwrap();
    fs::write(
        &loser_active,
        replace_frontmatter_scalar(&loser_raw, "status", "active"),
    )
    .unwrap();
    project.git_commit_all("adversarial: invert applied keep-memory winner");
    assert_memory_record(&winner_archive, &winner_id, "archived", body);
    assert_memory_record(&loser_active, &loser_id, "active", body);

    let inverted = CommandFailureSnapshot::capture(&project);
    let rebuild_error = project.rem_err(&["rebuild"]);
    assert!(
        rebuild_error.contains(&format!(
            "applied resolution for {conflict_id} no longer keeps memory {winner_id}"
        )),
        "{rebuild_error}"
    );
    inverted.assert_unchanged(&project, "rejected rebuild");

    let retry_error = project.rem_err(&[
        "conflict",
        "batch",
        "apply",
        &batch_id,
        "--approve",
        &digest,
        "--approver",
        "must-not-accept-inverted-memory-selection",
    ]);
    assert!(
        retry_error.contains(&format!(
            "applied resolution for {conflict_id} no longer keeps memory {winner_id}"
        )),
        "{retry_error}"
    );
    inverted.assert_unchanged(&project, "rejected same-digest retry");
}

#[test]
fn applied_temporal_resolution_rejects_conflict_free_fact_inversion_without_side_effects() {
    if !pty_driver_is_available() {
        eprintln!("skipping conflict batch PTY test because util-linux script is not installed");
        return;
    }

    let project = TempProject::new("applied-fact-inversion");
    project.init();

    let competing_body =
        "# Editor preference 2024\n@fact User | PREFERS | Vim | valid_from=2024-01-01";
    let kept_body =
        "# Editor preference 2025\n@fact User | PREFERS | Helix | valid_from=2025-01-01";
    let competing_memory = added_id(&project.rem_ok(&["add", "--long", competing_body]));
    let kept_memory = added_id(&project.rem_ok(&["add", "--long", kept_body]));
    let competing_source = project
        .vault
        .join("memories/long")
        .join(format!("{competing_memory}.md"));
    let kept_source = project
        .vault
        .join("memories/long")
        .join(format!("{kept_memory}.md"));
    let original_competing_source = fs::read_to_string(&competing_source).unwrap();

    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exclusive-current-conflict",
    );
    let evidence = project.rem_ok(&["conflict", "show", &conflict_id]);
    let competing_fact = fact_id_for_object(&evidence, "Vim");
    let kept_fact = fact_id_for_object(&evidence, "Helix");
    let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
    let batch_id = created_batch_id(&created);
    assert!(created.contains("items=1"), "{created}");

    let reviewed =
        project.review_in_pty(&batch_id, &[format!("historical {kept_fact} 2025-01-01")]);
    assert_output_success(&reviewed, "mark-historical PTY review");
    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    let digest = scalar(&status, "review_digest");
    assert_strong_digest(&digest, "review");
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
    assert!(applied.contains("resolved=1"), "{applied}");
    assert!(project.rem_ok(&["conflict", "list"]).is_empty());

    let resolved_competing_source = fs::read_to_string(&competing_source).unwrap();
    assert!(
        resolved_competing_source.contains("expired_at=2025-01-01"),
        "{resolved_competing_source}"
    );
    let resolved_kept_source = fs::read_to_string(&kept_source).unwrap();
    assert!(!resolved_kept_source.contains("expired_at="));

    // Restore the original competing fact and expire the approved kept fact instead.
    // Both original fact records remain present and exactly one is current, so the raw
    // state is conflict-free while being the inverse of the human-approved selection.
    fs::write(&competing_source, &original_competing_source).unwrap();
    fs::write(
        &kept_source,
        expire_fact_line(&resolved_kept_source, "Helix", "2025-06-01"),
    )
    .unwrap();
    project.git_commit_all("adversarial: invert applied temporal fact selection");
    let inverted_competing = fs::read_to_string(&competing_source).unwrap();
    let inverted_kept = fs::read_to_string(&kept_source).unwrap();
    assert!(inverted_competing.contains(&format!("id: {competing_memory}")));
    assert!(inverted_competing.contains("@fact User | PREFERS | Vim"));
    assert!(!inverted_competing.contains("expired_at="));
    assert!(inverted_kept.contains(&format!("id: {kept_memory}")));
    assert!(inverted_kept.contains("@fact User | PREFERS | Helix"));
    assert!(inverted_kept.contains("expired_at=2025-06-01"));

    let inverted = CommandFailureSnapshot::capture(&project);
    let rebuild_error = project.rem_err(&["rebuild"]);
    assert_temporal_inversion_rejection(&rebuild_error, &conflict_id, &kept_fact, &kept_memory);
    inverted.assert_unchanged(&project, "rejected rebuild");

    let retry_error = project.rem_err(&[
        "conflict",
        "batch",
        "apply",
        &batch_id,
        "--approve",
        &digest,
        "--approver",
        "must-not-accept-inverted-fact-selection",
    ]);
    assert_temporal_inversion_rejection(&retry_error, &conflict_id, &kept_fact, &kept_memory);
    inverted.assert_unchanged(&project, "rejected same-digest retry");

    // The assertion above is about identity, not just cardinality: the competing fact
    // selected by the hostile inversion is the exact original competing fact.
    assert_ne!(competing_fact, kept_fact);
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

fn fact_id_for_object(output: &str, object: &str) -> String {
    let mut fact_id = None;
    for line in output.lines() {
        if let Some(value) = line.strip_prefix("fact_id: ") {
            fact_id = Some(value.to_string());
        } else if line == format!("object: {object}")
            && let Some(fact_id) = fact_id.take()
        {
            return fact_id;
        }
    }
    panic!("missing fact for object {object:?} in {output:?}");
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

fn assert_output_success(output: &Output, action: &str) {
    assert!(
        output.status.success(),
        "{action} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn replace_frontmatter_scalar(raw: &str, key: &str, value: &str) -> String {
    let prefix = format!("{key}: ");
    let mut delimiter_count = 0usize;
    let mut replacements = 0usize;
    let lines = raw
        .lines()
        .map(|line| {
            if line == "---" {
                delimiter_count += 1;
            }
            if delimiter_count == 1 && line.starts_with(&prefix) {
                replacements += 1;
                format!("{prefix}{value}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(replacements, 1, "missing unique {key:?} in {raw}");
    let mut replaced = lines.join("\n");
    if raw.ends_with('\n') {
        replaced.push('\n');
    }
    replaced
}

fn expire_fact_line(raw: &str, object: &str, expired_at: &str) -> String {
    let mut replacements = 0usize;
    let lines = raw
        .lines()
        .map(|line| {
            let matches_object = line
                .strip_prefix("@fact ")
                .and_then(|directive| directive.split('|').nth(2))
                .is_some_and(|candidate| candidate.trim() == object);
            if matches_object {
                assert!(
                    !line.contains("expired_at=") && !line.contains("expired-at="),
                    "fact was already expired: {line}"
                );
                replacements += 1;
                format!("{line} | expired_at={expired_at}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        replacements, 1,
        "missing unique @fact object {object:?} in {raw}"
    );
    let mut replaced = lines.join("\n");
    if raw.ends_with('\n') {
        replaced.push('\n');
    }
    replaced
}

fn assert_memory_record(path: &Path, id: &str, status: &str, body: &str) {
    let raw = fs::read_to_string(path).unwrap();
    assert!(raw.contains(&format!("id: {id}")), "{raw}");
    assert!(raw.contains(&format!("status: {status}")), "{raw}");
    assert!(raw.contains(body), "{raw}");
}

fn assert_temporal_inversion_rejection(
    error: &str,
    conflict_id: &str,
    kept_fact: &str,
    kept_memory: &str,
) {
    let selected_outcome_rejection = error.contains(&format!(
        "applied resolution for {conflict_id} no longer keeps fact {kept_fact} current"
    ));
    let immutable_body_rejection = error.contains(&format!(
        "conflict ledger source body changed for memory {kept_memory}"
    ));
    assert!(
        selected_outcome_rejection || immutable_body_rejection,
        "temporal inversion was not rejected as an applied-selection violation: {error}"
    );
}

fn snapshot_regular_tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut snapshot = Vec::new();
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
            } else if path.is_file() {
                let raw = fs::read(&path).unwrap();
                snapshot.push((path, raw));
            }
        }
    }
    snapshot.sort_by(|left, right| left.0.cmp(&right.0));
    snapshot
}

fn markdown_file_count_recursive(dir: &Path) -> usize {
    let mut count = 0;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "md") {
                count += 1;
            }
        }
    }
    count
}

fn markdown_documents(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "md"))
        .map(|path| fs::read_to_string(path).unwrap())
        .collect()
}
