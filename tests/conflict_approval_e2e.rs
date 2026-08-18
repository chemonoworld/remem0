#![cfg(unix)]

mod support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ed25519_dalek::SigningKey;
use ssh_key::{
    HashAlg, PublicKey,
    public::{Ed25519PublicKey, KeyData, SkEd25519},
};
use support::{
    approval::{
        ApprovalSignerMode, ApprovalSnapshot, SK_APPLICATION, TestApprovalSigner,
        run_signer_process_if_requested,
    },
    pty::{PtyCommand, run_lines},
};

const WRONG_KEY_SEED: [u8; 32] = [0xa7; 32];

#[test]
fn approval_signer_process() {
    run_signer_process_if_requested();
}

#[derive(Clone, Debug)]
struct ProjectHandle {
    root: PathBuf,
    rem_home: PathBuf,
    vault: PathBuf,
}

impl ProjectHandle {
    fn rem_strings(&self, args: &[String]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .current_dir(&self.root)
            .args(["--color", "never"])
            .args(args)
            .output()
            .unwrap_or_else(|error| panic!("failed to execute rem {args:?}: {error}"))
    }

    fn pty_strings(
        &self,
        args: &[String],
        lines: &[&str],
        environment: &[(&str, &str)],
        timeout: Duration,
    ) -> Output {
        let mut command = PtyCommand::new(env!("CARGO_BIN_EXE_rem"));
        command
            .args(["--color", "never"])
            .args(args)
            .env("REM_HOME", &self.rem_home)
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("FORCE_COLOR")
            .current_dir(&self.root);
        for (name, value) in environment {
            command.env(name, value);
        }
        run_lines(command, lines.iter().copied(), timeout)
    }
}

struct TempProject {
    handle: ProjectHandle,
    signer: TestApprovalSigner,
}

impl TempProject {
    fn initialized(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rem-conflict-approval-e2e-{name}-{}-{nonce}",
            std::process::id()
        ));
        let handle = ProjectHandle {
            rem_home: root.join("home"),
            vault: root.join("vault"),
            root,
        };
        fs::create_dir_all(&handle.vault).unwrap();
        git_ok_at(&handle.vault, &["init"]);
        git_ok_at(
            &handle.vault,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/example/rem-conflict-approval-e2e.git",
            ],
        );
        let signer = TestApprovalSigner::ensure_in(&handle.root);
        let project = Self { handle, signer };
        project.rem_ok(&[
            "init",
            "--root",
            project.handle.vault.to_str().unwrap(),
            "--storage",
            "local",
        ]);
        project.rem_ok_strings(project.signer.enroll_args());
        project.assert_clean();
        project
    }

    fn rem(&self, args: &[&str]) -> Output {
        let args = args
            .iter()
            .map(|value| (*value).to_string())
            .collect::<Vec<_>>();
        self.handle.rem_strings(&args)
    }

    fn rem_ok(&self, args: &[&str]) -> String {
        assert_success(self.rem(args), &format!("rem {args:?}"))
    }

    fn rem_ok_strings(&self, args: Vec<String>) -> String {
        assert_success(self.handle.rem_strings(&args), &format!("rem {args:?}"))
    }

    fn snapshot(&self) -> ApprovalSnapshot {
        ApprovalSnapshot::capture(&self.handle.vault, &self.handle.rem_home, &self.signer)
    }

    fn duplicate(&self, label: &str) -> DuplicateFixture {
        let body = format!(
            "# Approval E2E {label}\nThe same exact body creates a deterministic duplicate conflict."
        );
        let first = added_id(&self.rem_ok(&["add", "--short", &body]));
        let second = added_id(&self.rem_ok(&["add", "--short", &body]));
        assert_ne!(first, second);
        let listed = self.rem_ok(&["conflict", "list"]);
        let conflict_id = conflict_id_for_kind(&listed, "exact-active-duplicate");
        let created = self.rem_ok(&["conflict", "batch", "create", "--all-open"]);
        let batch_id = created_batch_id(&created);
        assert!(created.contains("items=1"), "unexpected batch: {created}");
        DuplicateFixture {
            body,
            first,
            conflict_id,
            batch_id,
        }
    }

    fn review(
        &self,
        batch_id: &str,
        choice: &str,
        reviewer: &str,
        signing: Option<Vec<String>>,
    ) -> Output {
        let args = review_args(batch_id, reviewer, signing);
        self.handle
            .pty_strings(&args, &[choice], &[], Duration::from_secs(30))
    }

    fn review_with_environment(
        &self,
        batch_id: &str,
        choice: &str,
        reviewer: &str,
        signing: Option<Vec<String>>,
        environment: &[(&str, &str)],
    ) -> Output {
        let args = review_args(batch_id, reviewer, signing);
        self.handle
            .pty_strings(&args, &[choice], environment, Duration::from_secs(30))
    }

    fn accept(&self, conflict_id: &str, signing: Option<Vec<String>>) -> Output {
        let mut args = vec![
            "conflict".to_string(),
            "accept".to_string(),
            conflict_id.to_string(),
            "--reason".to_string(),
            "explicit E2E acceptance".to_string(),
        ];
        if let Some(signing) = signing {
            args.extend(signing);
        }
        self.handle
            .pty_strings(&args, &[], &[], Duration::from_secs(30))
    }

    fn resolve(&self, conflict_id: &str, keep: &str, signing: Option<Vec<String>>) -> Output {
        let mut args = vec![
            "conflict".to_string(),
            "resolve".to_string(),
            conflict_id.to_string(),
            "--keep".to_string(),
            keep.to_string(),
        ];
        if let Some(signing) = signing {
            args.extend(signing);
        }
        self.handle
            .pty_strings(&args, &[], &[], Duration::from_secs(30))
    }

    fn apply(
        &self,
        batch_id: &str,
        digest: &str,
        approver: &str,
        signing: Option<Vec<String>>,
    ) -> Output {
        let mut args = vec![
            "conflict".to_string(),
            "batch".to_string(),
            "apply".to_string(),
            batch_id.to_string(),
            "--approve".to_string(),
            digest.to_string(),
            "--approver".to_string(),
            approver.to_string(),
        ];
        if let Some(signing) = signing {
            args.extend(signing);
        }
        self.handle.rem_strings(&args)
    }

    fn status(&self) -> String {
        self.rem_ok(&["approval", "status"])
    }

    fn assert_clean(&self) {
        assert_eq!(git_ok_at(&self.handle.vault, &["status", "--short"]), "");
        let tx = self.handle.vault.join(".rem/tx");
        assert!(
            fs::read_dir(tx).unwrap().next().is_none(),
            "transaction residue remained"
        );
    }

    fn restore(&self, path: &Path) {
        let relative = path.strip_prefix(&self.handle.vault).unwrap();
        git_ok_at(
            &self.handle.vault,
            &["restore", "--", relative.to_str().unwrap()],
        );
        self.rem_ok(&["rebuild"]);
        self.assert_clean();
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.handle.root);
    }
}

#[derive(Debug)]
struct DuplicateFixture {
    body: String,
    first: String,
    conflict_id: String,
    batch_id: String,
}

#[test]
fn enrollment_review_apply_cross_links_are_committed_and_retry_never_signs() {
    let project = TempProject::initialized("happy");
    let enrolled = project.status();
    assert_eq!(output_scalar(&enrolled, "approval_trust"), "enrolled");
    assert_eq!(output_scalar(&enrolled, "trust_epoch"), "0");
    assert_eq!(output_scalar(&enrolled, "anchors"), "1");
    assert_eq!(output_scalar(&enrolled, "proofs"), "1");

    let fixture = project.duplicate("happy path");
    let review = project.review(
        &fixture.batch_id,
        "keep-both",
        "display-only-reviewer",
        Some(project.signer.signing_args()),
    );
    assert_success(review, "signed batch review");

    let item_path = project
        .handle
        .vault
        .join("conflicts/batches")
        .join(&fixture.batch_id)
        .join("items")
        .join(format!("{}.md", fixture.conflict_id));
    let item = fs::read_to_string(&item_path).unwrap();
    let review_proof = document_scalar(&item, "human_approval_id");
    assert!(review_proof.starts_with("approval-sha256-"));
    assert_eq!(
        document_scalar(&item, "human_approval_action"),
        "batch-review"
    );
    assert_eq!(
        document_scalar(&item, "human_decided_by"),
        "display-only-reviewer"
    );
    assert!(approval_proof_path(&project, review_proof).is_file());

    let plan = project.rem_ok(&["conflict", "batch", "plan", &fixture.batch_id]);
    let digest = output_scalar(&plan, "review_digest").to_string();
    let applied = assert_success(
        project.apply(
            &fixture.batch_id,
            &digest,
            "display-only-approver",
            Some(project.signer.signing_args()),
        ),
        "signed batch apply",
    );
    assert!(applied.contains("applied"), "{applied}");

    let batch_path = project
        .handle
        .vault
        .join("conflicts/batches")
        .join(&fixture.batch_id)
        .join("batch.md");
    let batch = fs::read_to_string(&batch_path).unwrap();
    let apply_proof = document_scalar(&batch, "final_approval_id");
    assert!(apply_proof.starts_with("approval-sha256-"));
    assert_ne!(apply_proof, review_proof);
    assert_eq!(
        document_scalar(&batch, "final_approved_by"),
        "display-only-approver"
    );
    assert!(approval_proof_path(&project, apply_proof).is_file());
    assert_git_tracks(
        &project.handle.vault,
        &approval_proof_path(&project, review_proof),
    );
    assert_git_tracks(
        &project.handle.vault,
        &approval_proof_path(&project, apply_proof),
    );
    assert_eq!(
        git_ok_at(&project.handle.vault, &["log", "-1", "--pretty=%s"]),
        format!("rem: apply conflict batch {}\n", fixture.batch_id)
    );

    let final_status = project.status();
    assert_eq!(output_scalar(&final_status, "proofs"), "3");
    project.rem_ok(&["rebuild"]);
    project.assert_clean();

    project.signer.clear_invocations();
    project
        .signer
        .set_mode(ApprovalSignerMode::HangUntilReleased);
    let retry = assert_success(
        project.apply(
            &fixture.batch_id,
            &digest,
            "ignored-on-idempotent-retry",
            Some(project.signer.signing_args_with_timeout(1)),
        ),
        "applied retry",
    );
    assert!(retry.contains("no-op"), "{retry}");
    assert_eq!(
        project.signer.invocation_count(),
        0,
        "an applied retry reached the external signer"
    );
    project.assert_clean();
}

#[test]
fn display_labels_and_test_environment_are_not_authorization() {
    let project = TempProject::initialized("metadata-is-not-auth");
    let fixture = project.duplicate("metadata is not authentication");
    project.signer.clear_invocations();

    let before_review = project.snapshot();
    let review = project.review_with_environment(
        &fixture.batch_id,
        "keep-both",
        "root-security-officer",
        None,
        &[
            ("REM_TEST_APPROVAL_SIGNER_PROCESS", "1"),
            ("REM_APPROVAL_BYPASS", "1"),
            ("SSH_AUTH_SOCK", "/tmp/nonexistent-agent.sock"),
        ],
    );
    assert_failed_with(&review, "--approval-key", "unsigned batch review");
    before_review.assert_completely_unchanged(
        &project.handle.vault,
        &project.handle.rem_home,
        &project.signer,
        "unsigned batch review",
    );

    let before_accept = project.snapshot();
    let accept = project.accept(&fixture.conflict_id, None);
    assert_failed_with(&accept, "--approval-key", "unsigned direct accept");
    before_accept.assert_completely_unchanged(
        &project.handle.vault,
        &project.handle.rem_home,
        &project.signer,
        "unsigned direct accept",
    );

    let before_resolve = project.snapshot();
    let resolve = project.resolve(&fixture.conflict_id, &fixture.first, None);
    assert_failed_with(&resolve, "--approval-key", "unsigned direct resolve");
    before_resolve.assert_completely_unchanged(
        &project.handle.vault,
        &project.handle.rem_home,
        &project.signer,
        "unsigned direct resolve",
    );

    assert_success(
        project.review(
            &fixture.batch_id,
            "keep-both",
            "real-display-label",
            Some(project.signer.signing_args()),
        ),
        "setup signed review",
    );
    let plan = project.rem_ok(&["conflict", "batch", "plan", &fixture.batch_id]);
    let digest = output_scalar(&plan, "review_digest").to_string();
    project.signer.clear_invocations();
    let before_apply = project.snapshot();
    let apply = project.apply(&fixture.batch_id, &digest, "root-security-officer", None);
    assert_failed_with(&apply, "--approval-key", "unsigned batch apply");
    before_apply.assert_completely_unchanged(
        &project.handle.vault,
        &project.handle.rem_home,
        &project.signer,
        "unsigned batch apply",
    );
}

#[test]
fn invalid_sshsig_variants_and_cross_purpose_replay_fail_closed() {
    let project = TempProject::initialized("bad-signatures");
    let fixture = project.duplicate("bad signature variants");

    let modes = [
        (ApprovalSignerMode::Replay, "SSHSIG"),
        (
            ApprovalSignerMode::MissingUserPresence,
            "required user-presence",
        ),
        (
            ApprovalSignerMode::MissingUserVerification,
            "required user-presence",
        ),
        (ApprovalSignerMode::WrongKey, "pinned key"),
        (ApprovalSignerMode::WrongMessage, "verification failed"),
        (ApprovalSignerMode::Malformed, "malformed OpenSSH SSHSIG"),
        (
            ApprovalSignerMode::NonzeroAfterOutput,
            "external signer failed",
        ),
    ];
    for (mode, needle) in modes {
        project.signer.set_mode(mode);
        let before = project.snapshot();
        let output = project.review(
            &fixture.batch_id,
            "keep-both",
            "adversarial-signer",
            Some(project.signer.signing_args()),
        );
        assert_failed_with(&output, needle, &format!("signer mode {mode:?}"));
        before.assert_rejected_atomically(
            &project.handle.vault,
            &project.handle.rem_home,
            &project.signer,
            &format!("signer mode {mode:?}"),
        );
    }

    project.signer.set_mode(ApprovalSignerMode::Success);
    assert_success(
        project.review(
            &fixture.batch_id,
            "keep-both",
            "valid-after-rejections",
            Some(project.signer.signing_args()),
        ),
        "valid review after signer rejection matrix",
    );
    let plan = project.rem_ok(&["conflict", "batch", "plan", &fixture.batch_id]);
    let digest = output_scalar(&plan, "review_digest").to_string();

    project.signer.set_mode(ApprovalSignerMode::Replay);
    let before_apply = project.snapshot();
    let replayed_review_as_apply = project.apply(
        &fixture.batch_id,
        &digest,
        "cross-purpose-replay",
        Some(project.signer.signing_args()),
    );
    assert_failed_with(
        &replayed_review_as_apply,
        "SSHSIG",
        "review SSHSIG replayed as apply",
    );
    before_apply.assert_rejected_atomically(
        &project.handle.vault,
        &project.handle.rem_home,
        &project.signer,
        "review SSHSIG replayed as apply",
    );
}

#[test]
fn signer_timeout_holds_no_transaction_lock_and_locked_cas_rejects_race() {
    let project = TempProject::initialized("timeout-and-race");
    let fixture = project.duplicate("timeout and state race");

    project
        .signer
        .set_mode(ApprovalSignerMode::HangUntilReleased);
    let before_timeout = project.snapshot();
    let started = Instant::now();
    let timed_out = project.handle.pty_strings(
        &review_args(
            &fixture.batch_id,
            "timeout-reviewer",
            Some(project.signer.signing_args_with_timeout(1)),
        ),
        &["keep-both"],
        &[],
        Duration::from_secs(10),
    );
    assert_failed_with(&timed_out, "timeout", "hung signer timeout");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "bounded signer timeout took {:?}",
        started.elapsed()
    );
    before_timeout.assert_rejected_atomically(
        &project.handle.vault,
        &project.handle.rem_home,
        &project.signer,
        "hung signer timeout",
    );

    project
        .signer
        .set_mode(ApprovalSignerMode::HangUntilReleased);
    let review_handle = project.handle.clone();
    let signing = project.signer.signing_args_with_timeout(10);
    let batch_id = fixture.batch_id.clone();
    let review_thread = thread::spawn(move || {
        review_handle.pty_strings(
            &review_args(&batch_id, "racing-reviewer", Some(signing)),
            &["keep-both"],
            &[],
            Duration::from_secs(20),
        )
    });
    project.signer.wait_until_ready(Duration::from_secs(10));

    let (send, receive) = mpsc::channel();
    let writer = project.handle.clone();
    let racing_body = fixture.body.clone();
    let writer_thread = thread::spawn(move || {
        let output = writer.rem_strings(&["add".to_string(), "--short".to_string(), racing_body]);
        let _ = send.send(output);
    });
    let concurrent = match receive.recv_timeout(Duration::from_secs(5)) {
        Ok(output) => output,
        Err(error) => {
            project.signer.release();
            let _ = review_thread.join();
            let _ = writer_thread.join();
            panic!("concurrent writer could not finish while signer waited: {error}");
        }
    };
    assert_success(concurrent, "concurrent writer while signer waited");
    writer_thread.join().unwrap();
    let after_writer = project.snapshot();
    let proof_count_after_writer = approval_file_count(&project, "proofs");

    project.signer.release();
    let raced_review = review_thread.join().unwrap();
    assert!(
        !raced_review.status.success(),
        "review unexpectedly committed a stale signed subject\n{}",
        combined_output(&raced_review)
    );
    after_writer.assert_rejected_atomically(
        &project.handle.vault,
        &project.handle.rem_home,
        &project.signer,
        "locked review CAS after concurrent conflict change",
    );
    assert_eq!(
        approval_file_count(&project, "proofs"),
        proof_count_after_writer,
        "stale review left an orphan proof"
    );
    project.assert_clean();
}

#[test]
fn rotation_requires_both_keys_rejects_replay_and_disables_the_old_key() {
    let project = TempProject::initialized("rotation");
    let wrong_public_key_path = project.handle.root.join("rotated-human-sk.pub");
    let (wrong_public_key, wrong_fingerprint) = public_key_for_seed(&WRONG_KEY_SEED);
    fs::write(&wrong_public_key_path, format!("{wrong_public_key}\n")).unwrap();

    project
        .signer
        .set_mode(ApprovalSignerMode::HangUntilReleased);
    let rotate_command = rotation_args(
        &project.signer,
        &wrong_public_key_path,
        &wrong_fingerprint,
        10,
    );
    let rotation_handle = project.handle.clone();
    let rotation = thread::spawn(move || rotation_handle.rem_strings(&rotate_command));
    project.signer.wait_until_ready(Duration::from_secs(10));
    project.signer.set_mode(ApprovalSignerMode::WrongKey);
    project.signer.release();
    assert_success(rotation.join().unwrap(), "two-key rotation");

    let status = project.status();
    assert_eq!(output_scalar(&status, "trust_epoch"), "1");
    assert_eq!(output_scalar(&status, "anchors"), "2");
    assert_eq!(output_scalar(&status, "proofs"), "3");
    assert_eq!(output_scalar(&status, "fingerprint"), wrong_fingerprint);
    project.assert_clean();

    let fixture = project.duplicate("old key after rotation");
    project.signer.set_mode(ApprovalSignerMode::Replay);
    let before_rotation_replay = project.snapshot();
    let replay = project.accept(&fixture.conflict_id, Some(project.signer.signing_args()));
    assert_failed_with(&replay, "SSHSIG", "rotation proof replayed as accept");
    before_rotation_replay.assert_rejected_atomically(
        &project.handle.vault,
        &project.handle.rem_home,
        &project.signer,
        "rotation proof replayed as accept",
    );

    project.signer.set_mode(ApprovalSignerMode::Success);
    let before_old_key = project.snapshot();
    let old_key = project.accept(&fixture.conflict_id, Some(project.signer.signing_args()));
    assert_failed_with(&old_key, "pinned key", "old key after rotation");
    before_old_key.assert_rejected_atomically(
        &project.handle.vault,
        &project.handle.rem_home,
        &project.signer,
        "old key after rotation",
    );

    project.signer.set_mode(ApprovalSignerMode::WrongKey);
    let accepted = assert_success(
        project.accept(&fixture.conflict_id, Some(project.signer.signing_args())),
        "accept with rotated key",
    );
    assert!(accepted.contains("staged"), "{accepted}");
    assert_eq!(output_scalar(&project.status(), "proofs"), "4");

    let rollback = TempProject::initialized("rotation-replay-rollback");
    let rollback_public_key = rollback.handle.root.join("rotated-human-sk.pub");
    fs::write(&rollback_public_key, format!("{wrong_public_key}\n")).unwrap();
    let before_failed_rotation = rollback.snapshot();
    rollback
        .signer
        .set_mode(ApprovalSignerMode::HangUntilReleased);
    let args = rotation_args(
        &rollback.signer,
        &rollback_public_key,
        &wrong_fingerprint,
        10,
    );
    let handle = rollback.handle.clone();
    let failed_rotation = thread::spawn(move || handle.rem_strings(&args));
    rollback.signer.wait_until_ready(Duration::from_secs(10));
    // The first (old-key) authorization writes its SSHSIG into the replay slot.
    // The second signer invocation then replays it for the distinct possession
    // namespace, which must reject the entire append-only rotation atomically.
    rollback.signer.set_mode(ApprovalSignerMode::Replay);
    rollback.signer.release();
    let output = failed_rotation.join().unwrap();
    assert_failed_with(&output, "SSHSIG", "rotation authorization replay");
    before_failed_rotation.assert_rejected_atomically(
        &rollback.handle.vault,
        &rollback.handle.rem_home,
        &rollback.signer,
        "rotation authorization replay",
    );
    let status = rollback.status();
    assert_eq!(output_scalar(&status, "trust_epoch"), "0");
    assert_eq!(output_scalar(&status, "anchors"), "1");
    assert_eq!(output_scalar(&status, "proofs"), "1");
}

#[test]
fn direct_accept_and_resolve_both_require_and_record_real_proofs() {
    let accepted_project = TempProject::initialized("direct-accept");
    let accepted_fixture = accepted_project.duplicate("direct accept");
    let accepted = assert_success(
        accepted_project.accept(
            &accepted_fixture.conflict_id,
            Some(accepted_project.signer.signing_args()),
        ),
        "direct signed accept",
    );
    assert!(accepted.contains("staged"), "{accepted}");
    assert!(accepted.contains("not applied"), "{accepted}");
    let accepted_plan =
        accepted_project.rem_ok(&["conflict", "batch", "plan", &accepted_fixture.batch_id]);
    assert!(accepted_plan.contains("keep-both"), "{accepted_plan}");
    assert_eq!(output_scalar(&accepted_project.status(), "proofs"), "2");

    let resolved_project = TempProject::initialized("direct-resolve");
    let resolved_fixture = resolved_project.duplicate("direct resolve");
    let resolved = assert_success(
        resolved_project.resolve(
            &resolved_fixture.conflict_id,
            &resolved_fixture.first,
            Some(resolved_project.signer.signing_args()),
        ),
        "direct signed resolve",
    );
    assert!(resolved.contains("staged"), "{resolved}");
    assert!(resolved.contains("decision=keep-memory"), "{resolved}");
    let item = fs::read_to_string(
        resolved_project
            .handle
            .vault
            .join("conflicts/batches")
            .join(&resolved_fixture.batch_id)
            .join("items")
            .join(format!("{}.md", resolved_fixture.conflict_id)),
    )
    .unwrap();
    assert_eq!(document_scalar(&item, "human_approval_action"), "resolve");
    assert_eq!(document_scalar(&item, "keep"), resolved_fixture.first);
    assert_eq!(output_scalar(&resolved_project.status(), "proofs"), "2");
}

#[test]
fn in_flight_config_swap_cannot_redirect_the_pinned_vault_or_anchor() {
    let victim = TempProject::initialized("config-swap-victim");
    let attacker = TempProject::initialized("config-swap-attacker");
    let fixture = victim.duplicate("config swap victim");
    let victim_status = victim.status();
    let attacker_status = attacker.status();
    let victim_anchor = output_scalar(&victim_status, "anchor_id").to_string();
    let attacker_anchor = output_scalar(&attacker_status, "anchor_id").to_string();
    assert_ne!(victim_anchor, attacker_anchor);
    let attacker_head = git_ok_at(&attacker.handle.vault, &["rev-parse", "HEAD"]);

    victim
        .signer
        .set_mode(ApprovalSignerMode::HangUntilReleased);
    let handle = victim.handle.clone();
    let signing = victim.signer.signing_args_with_timeout(10);
    let batch_id = fixture.batch_id.clone();
    let review = thread::spawn(move || {
        handle.pty_strings(
            &review_args(&batch_id, "config-swap-reviewer", Some(signing)),
            &["keep-both"],
            &[],
            Duration::from_secs(20),
        )
    });
    victim.signer.wait_until_ready(Duration::from_secs(10));

    let victim_config = victim.handle.rem_home.join("config.toml");
    let original_config = fs::read(&victim_config).unwrap();
    fs::copy(attacker.handle.rem_home.join("config.toml"), &victim_config).unwrap();
    victim.signer.set_mode(ApprovalSignerMode::Success);
    victim.signer.release();
    let output = review.join().unwrap();
    fs::write(&victim_config, original_config).unwrap();
    assert_success(output, "review during config swap");

    assert_eq!(
        git_ok_at(&attacker.handle.vault, &["rev-parse", "HEAD"]),
        attacker_head,
        "in-flight operation was redirected into the swapped config vault"
    );
    let item = fs::read_to_string(
        victim
            .handle
            .vault
            .join("conflicts/batches")
            .join(&fixture.batch_id)
            .join("items")
            .join(format!("{}.md", fixture.conflict_id)),
    )
    .unwrap();
    let proof_id = document_scalar(&item, "human_approval_id");
    let proof = fs::read_to_string(approval_proof_path(&victim, proof_id)).unwrap();
    assert_eq!(toml_scalar(&proof, "signer_anchor_id"), victim_anchor);
    assert_ne!(toml_scalar(&proof, "signer_anchor_id"), attacker_anchor);
    victim.assert_clean();
    attacker.assert_clean();
}

#[test]
fn trust_records_ledger_links_orphans_and_v2_downgrades_reject_rebuild_and_mutation() {
    let project = TempProject::initialized("tamper");
    let fixture = project.duplicate("tamper fixture");
    assert_success(
        project.review(
            &fixture.batch_id,
            "keep-both",
            "tamper-reviewer",
            Some(project.signer.signing_args()),
        ),
        "tamper fixture review",
    );
    let plan = project.rem_ok(&["conflict", "batch", "plan", &fixture.batch_id]);
    let digest = output_scalar(&plan, "review_digest").to_string();
    assert_success(
        project.apply(
            &fixture.batch_id,
            &digest,
            "tamper-approver",
            Some(project.signer.signing_args()),
        ),
        "tamper fixture apply",
    );
    project.assert_clean();

    let vault = project.handle.vault.join("approvals/vault.toml");
    let anchor = only_file(&project.handle.vault.join("approvals/anchors"));
    let proof = approval_files(&project, "proofs")
        .into_iter()
        .next()
        .expect("applied fixture must contain approval proofs");
    for (label, path) in [
        ("approval vault", vault.clone()),
        ("approval anchor", anchor),
        ("approval proof", proof),
    ] {
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(b"\nforged_unknown_field = true\n");
        fs::write(&path, &bytes).unwrap();
        assert_rebuild_rejects_exact_dirty_state(&project, label);
        project.restore(&path);
    }

    let orphan_source = approval_files(&project, "proofs")
        .into_iter()
        .next()
        .expect("applied fixture must contain an approval proof");
    let orphan = project
        .handle
        .vault
        .join("approvals/proofs")
        .join(format!("approval-sha256-{}.toml", "0".repeat(64)));
    fs::copy(&orphan_source, &orphan).unwrap();
    assert_rebuild_rejects_exact_dirty_state(&project, "orphan/wrong-address proof");
    fs::remove_file(&orphan).unwrap();
    project.rem_ok(&["rebuild"]);
    project.assert_clean();

    let item_path = project
        .handle
        .vault
        .join("conflicts/batches")
        .join(&fixture.batch_id)
        .join("items")
        .join(format!("{}.md", fixture.conflict_id));
    let item = fs::read_to_string(&item_path).unwrap();
    let approval_id = document_scalar(&item, "human_approval_id").to_string();
    let forged_link = item.replacen(
        &format!("human_approval_id: {approval_id}"),
        &format!("human_approval_id: approval-sha256-{}", "0".repeat(64)),
        1,
    );
    assert_ne!(forged_link, item);
    fs::write(&item_path, forged_link).unwrap();
    assert_rebuild_rejects_exact_dirty_state(&project, "forged ledger/proof link");
    let before_mutation = project.snapshot();
    let mutation = project.rem(&[
        "commit",
        "--accept-external",
        "--non-interactive",
        "--message",
        "must reject forged approval link",
    ]);
    assert!(
        !mutation.status.success(),
        "mutation accepted forged ledger link\n{}",
        combined_output(&mutation)
    );
    before_mutation.assert_completely_unchanged(
        &project.handle.vault,
        &project.handle.rem_home,
        &project.signer,
        "mutation with forged ledger/proof link",
    );
    project.restore(&item_path);

    let batch_path = project
        .handle
        .vault
        .join("conflicts/batches")
        .join(&fixture.batch_id)
        .join("batch.md");
    let batch = fs::read_to_string(&batch_path).unwrap();
    let downgraded = batch.replacen("version: 3", "version: 2", 1);
    assert_ne!(downgraded, batch, "batch fixture was not ledger v3");
    fs::write(&batch_path, downgraded).unwrap();
    assert_rebuild_rejects_exact_dirty_state(&project, "post-enrollment v2 downgrade");
    project.restore(&batch_path);
}

#[test]
fn same_batch_old_group_proof_and_stale_review_proof_as_apply_are_rejected() {
    let project = TempProject::initialized("same-batch-proof-reuse");
    for label in ["first proof group", "second proof group"] {
        let body = format!(
            "# Same-batch approval group {label}\nTwo separate conflicts share one review ceremony."
        );
        project.rem_ok(&["add", "--short", &body]);
        project.rem_ok(&["add", "--short", &body]);
    }
    let listed = project.rem_ok(&["conflict", "list"]);
    let mut conflict_ids = conflict_ids_for_kind(&listed, "exact-active-duplicate");
    assert_eq!(conflict_ids.len(), 2, "unexpected conflicts: {listed}");
    conflict_ids.sort();
    let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
    let batch_id = created_batch_id(&created);
    assert!(created.contains("items=2"), "{created}");

    let reviewed = project.handle.pty_strings(
        &review_args(
            &batch_id,
            "group-reviewer",
            Some(project.signer.signing_args()),
        ),
        &["keep-both", "keep-both"],
        &[],
        Duration::from_secs(30),
    );
    assert_success(reviewed, "two-item group review");
    let items_dir = project
        .handle
        .vault
        .join("conflicts/batches")
        .join(&batch_id)
        .join("items");
    let first_path = items_dir.join(format!("{}.md", conflict_ids[0]));
    let second_path = items_dir.join(format!("{}.md", conflict_ids[1]));
    let original_group_proof = document_scalar(
        &fs::read_to_string(&first_path).unwrap(),
        "human_approval_id",
    )
    .to_string();
    assert_eq!(
        document_scalar(
            &fs::read_to_string(&second_path).unwrap(),
            "human_approval_id"
        ),
        original_group_proof,
        "one group review must anchor both exact items to one proof"
    );

    let mut revisit = review_args(
        &batch_id,
        "group-reviewer",
        Some(project.signer.signing_args()),
    );
    revisit.extend(["--revisit".to_string(), conflict_ids[0].clone()]);
    assert_success(
        project
            .handle
            .pty_strings(&revisit, &["keep-both"], &[], Duration::from_secs(30)),
        "single-item group revisit",
    );
    let revisited = fs::read_to_string(&first_path).unwrap();
    let replacement_proof = document_scalar(&revisited, "human_approval_id").to_string();
    assert_ne!(replacement_proof, original_group_proof);

    let forged_same_batch_item = revisited.replacen(
        &format!("human_approval_id: {replacement_proof}"),
        &format!("human_approval_id: {original_group_proof}"),
        1,
    );
    assert_ne!(forged_same_batch_item, revisited);
    fs::write(&first_path, forged_same_batch_item).unwrap();
    assert_rebuild_rejects_exact_dirty_state(&project, "old same-batch proof on revisited item");
    project.restore(&first_path);

    let plan = project.rem_ok(&["conflict", "batch", "plan", &batch_id]);
    let digest = output_scalar(&plan, "review_digest").to_string();
    assert_success(
        project.apply(
            &batch_id,
            &digest,
            "group-apply-approver",
            Some(project.signer.signing_args()),
        ),
        "two-item group apply",
    );
    let batch_path = project
        .handle
        .vault
        .join("conflicts/batches")
        .join(&batch_id)
        .join("batch.md");
    let applied = fs::read_to_string(&batch_path).unwrap();
    let apply_proof = document_scalar(&applied, "final_approval_id");
    assert_ne!(apply_proof, replacement_proof);
    let stale_review_as_apply = applied.replacen(
        &format!("final_approval_id: {apply_proof}"),
        &format!("final_approval_id: {replacement_proof}"),
        1,
    );
    assert_ne!(stale_review_as_apply, applied);
    fs::write(&batch_path, stale_review_as_apply).unwrap();
    assert_rebuild_rejects_exact_dirty_state(&project, "review proof reused as stale apply proof");
    project.restore(&batch_path);
}

fn review_args(batch_id: &str, reviewer: &str, signing: Option<Vec<String>>) -> Vec<String> {
    let mut args = vec![
        "conflict".to_string(),
        "batch".to_string(),
        "review".to_string(),
        batch_id.to_string(),
        "--reviewer".to_string(),
        reviewer.to_string(),
    ];
    if let Some(signing) = signing {
        args.extend(signing);
    }
    args
}

fn rotation_args(
    signer: &TestApprovalSigner,
    public_key: &Path,
    fingerprint: &str,
    timeout_seconds: u64,
) -> Vec<String> {
    vec![
        "approval".to_string(),
        "rotate".to_string(),
        "--public-key".to_string(),
        public_key.to_str().unwrap().to_string(),
        "--confirm-fingerprint".to_string(),
        fingerprint.to_string(),
        "--current-key".to_string(),
        signer.key_locator_path().to_str().unwrap().to_string(),
        "--new-key".to_string(),
        signer.key_locator_path().to_str().unwrap().to_string(),
        "--approval-signer".to_string(),
        signer.wrapper_path().to_str().unwrap().to_string(),
        "--approval-timeout-seconds".to_string(),
        timeout_seconds.to_string(),
    ]
}

fn public_key_for_seed(seed: &[u8; 32]) -> (String, String) {
    let signing_key = SigningKey::from_bytes(seed);
    let ed25519 = Ed25519PublicKey::from(signing_key.verifying_key());
    let public_key = PublicKey::new(KeyData::from(SkEd25519::new(ed25519, SK_APPLICATION)), "");
    (
        public_key.to_openssh().unwrap(),
        public_key.fingerprint(HashAlg::Sha256).to_string(),
    )
}

fn assert_rebuild_rejects_exact_dirty_state(project: &TempProject, label: &str) {
    let before = project.snapshot();
    let output = project.rem(&["rebuild"]);
    assert!(
        !output.status.success(),
        "rebuild accepted {label}\n{}",
        combined_output(&output)
    );
    before.assert_completely_unchanged(
        &project.handle.vault,
        &project.handle.rem_home,
        &project.signer,
        &format!("rebuild with {label}"),
    );
}

fn assert_success(output: Output, context: &str) -> String {
    assert!(
        output.status.success(),
        "{context} failed\n{}",
        combined_output(&output)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn assert_failed_with(output: &Output, needle: &str, context: &str) {
    let combined = combined_output(output);
    assert!(
        !output.status.success(),
        "{context} unexpectedly succeeded\n{combined}"
    );
    assert!(
        combined.contains(needle),
        "{context} did not report {needle:?}\n{combined}"
    );
}

fn combined_output(output: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn git_ok_at(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed\n{}",
        combined_output(&output)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn assert_git_tracks(vault: &Path, path: &Path) {
    let relative = path.strip_prefix(vault).unwrap().to_str().unwrap();
    git_ok_at(vault, &["ls-files", "--error-unmatch", "--", relative]);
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

fn conflict_ids_for_kind(output: &str, kind: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let columns = line.split('\t').collect::<Vec<_>>();
            (columns.get(2).copied() == Some(kind)).then(|| columns[0].to_string())
        })
        .collect()
}

fn created_batch_id(output: &str) -> String {
    output
        .split_whitespace()
        .find(|value| value.starts_with("batch-"))
        .unwrap_or_else(|| panic!("missing batch id in {output:?}"))
        .to_string()
}

fn output_scalar<'a>(output: &'a str, key: &str) -> &'a str {
    output
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{key}: ")))
        .unwrap_or_else(|| panic!("missing output scalar {key:?} in {output:?}"))
}

fn document_scalar<'a>(document: &'a str, key: &str) -> &'a str {
    document
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{key}: ")))
        .map(|value| value.trim_matches('"'))
        .unwrap_or_else(|| panic!("missing document scalar {key:?}"))
}

fn toml_scalar<'a>(document: &'a str, key: &str) -> &'a str {
    document
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{key} = ")))
        .map(|value| value.trim_matches('"'))
        .unwrap_or_else(|| panic!("missing TOML scalar {key:?}"))
}

fn approval_proof_path(project: &TempProject, id: &str) -> PathBuf {
    project
        .handle
        .vault
        .join("approvals/proofs")
        .join(format!("{id}.toml"))
}

fn approval_files(project: &TempProject, directory: &str) -> Vec<PathBuf> {
    let mut files = fs::read_dir(project.handle.vault.join("approvals").join(directory))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .collect::<Vec<_>>();
    files.sort();
    files
}

fn approval_file_count(project: &TempProject, directory: &str) -> usize {
    approval_files(project, directory).len()
}

fn only_file(directory: &Path) -> PathBuf {
    let files = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .collect::<Vec<_>>();
    assert_eq!(
        files.len(),
        1,
        "expected one file in {directory:?}: {files:?}"
    );
    files.into_iter().next().unwrap()
}
