#![cfg(unix)]

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const HOOK_READY_ENV: &str = "REM_CONCURRENCY_HOOK_READY";
const HOOK_RELEASE_ENV: &str = "REM_CONCURRENCY_HOOK_RELEASE";

struct TempProject {
    root: PathBuf,
    rem_home: PathBuf,
    vault: PathBuf,
}

struct DraftFixture {
    project: TempProject,
    batch_id: String,
    conflict_id: String,
    evidence_hash: String,
    first_memory_id: String,
    second_memory_id: String,
}

struct WaitedOutput {
    output: Output,
    timed_out: bool,
}

struct VaultSnapshot {
    head: String,
    batch: Vec<u8>,
    item: Vec<u8>,
    current_conflict: Option<Vec<u8>>,
    history: Vec<(String, Vec<u8>)>,
    index: Vec<u8>,
    sources: Vec<(String, Vec<u8>)>,
    git_status: String,
    git_index_tree: String,
    transaction_entries: Vec<String>,
}

impl VaultSnapshot {
    fn assert_unchanged(&self, current: &Self) {
        assert_eq!(current.head, self.head, "stale writer moved HEAD");
        assert!(current.batch == self.batch, "stale writer changed batch.md");
        assert!(
            current.item == self.item,
            "stale writer changed the batch item"
        );
        assert!(
            current.current_conflict == self.current_conflict,
            "stale writer changed the current conflict decision"
        );
        assert!(
            current.history == self.history,
            "stale writer changed append-only history"
        );
        assert!(
            current.index == self.index,
            "stale writer changed index bytes"
        );
        assert!(
            current.sources == self.sources,
            "stale writer changed an immutable source"
        );
        assert_eq!(
            current.git_status, self.git_status,
            "stale writer changed Git status"
        );
        assert_eq!(
            current.git_index_tree, self.git_index_tree,
            "stale writer changed the staged Git tree"
        );
        assert_eq!(
            current.transaction_entries, self.transaction_entries,
            "stale writer left transaction residue"
        );
    }
}

impl TempProject {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rem-conflict-batch-concurrency-{name}-{}-{nonce}",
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
            "https://github.com/example/rem-conflict-batch-concurrency-test.git",
        ]);
        self.rem_ok(&[
            "init",
            "--root",
            self.vault.to_str().unwrap(),
            "--storage",
            "local",
        ]);
        self.assert_clean_and_unlocked();
    }

    fn rem_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rem"));
        command
            .env("REM_HOME", &self.rem_home)
            .env_remove("REM_TEST_TRANSACTION_FAILPOINT")
            .env_remove(HOOK_READY_ENV)
            .env_remove(HOOK_RELEASE_ENV)
            .current_dir(&self.root)
            .args(["--color", "never"])
            .args(args);
        command
    }

    fn rem(&self, args: &[&str]) -> Output {
        self.rem_command(args).output().unwrap()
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

    fn spawn_blocked_rem(&self, args: &[&str], ready: &Path, release: &Path) -> Child {
        let mut command = self.rem_command(args);
        command
            .env(HOOK_READY_ENV, ready)
            .env(HOOK_RELEASE_ENV, release)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn spawn_rem(&self, args: &[&str]) -> Child {
        self.rem_command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn review_command(
        &self,
        batch_id: &str,
        reviewer: &str,
        revisit: Option<&str>,
        hook: Option<(&Path, &Path)>,
        transcript: Option<&Path>,
    ) -> Command {
        let shell_command = if revisit.is_some() {
            "exec \"$REM_CONCURRENCY_BIN\" --color never conflict batch review \"$BATCH_ID\" --reviewer \"$REVIEWER\" --revisit \"$REVISIT\""
        } else {
            "exec \"$REM_CONCURRENCY_BIN\" --color never conflict batch review \"$BATCH_ID\" --reviewer \"$REVIEWER\""
        };
        let mut command = Command::new("script");
        command
            .args([
                "--quiet",
                "--return",
                "--echo",
                "never",
                "--flush",
                "--command",
                shell_command,
            ])
            .arg(transcript.unwrap_or_else(|| Path::new("/dev/null")))
            .env("REM_HOME", &self.rem_home)
            .env("REM_CONCURRENCY_BIN", env!("CARGO_BIN_EXE_rem"))
            .env("BATCH_ID", batch_id)
            .env("REVIEWER", reviewer)
            .env("REVISIT", revisit.unwrap_or_default())
            .env_remove("REM_TEST_TRANSACTION_FAILPOINT")
            .env_remove(HOOK_READY_ENV)
            .env_remove(HOOK_RELEASE_ENV)
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("FORCE_COLOR")
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some((ready, release)) = hook {
            command
                .env(HOOK_READY_ENV, ready)
                .env(HOOK_RELEASE_ENV, release);
        }
        command
    }

    fn spawn_review(
        &self,
        batch_id: &str,
        reviewer: &str,
        revisit: Option<&str>,
        choice: &str,
        hook: Option<(&Path, &Path)>,
    ) -> Child {
        use std::io::Write;

        let mut child = self
            .review_command(batch_id, reviewer, revisit, hook, None)
            .spawn()
            .unwrap();
        writeln!(child.stdin.as_mut().unwrap(), "{choice}").unwrap();
        drop(child.stdin.take());
        child
    }

    fn spawn_waiting_review(&self, batch_id: &str, reviewer: &str, transcript: &Path) -> Child {
        self.review_command(batch_id, reviewer, None, None, Some(transcript))
            .spawn()
            .unwrap()
    }

    fn review_ok(
        &self,
        batch_id: &str,
        reviewer: &str,
        revisit: Option<&str>,
        choice: &str,
    ) -> String {
        let waited = wait_for_process(
            self.spawn_review(batch_id, reviewer, revisit, choice, None),
            Duration::from_secs(15),
        );
        assert!(!waited.timed_out, "PTY review timed out");
        assert_success(&waited.output, "PTY review");
        String::from_utf8_lossy(&waited.output.stdout).to_string()
    }

    fn install_blocking_pre_commit_hook(&self) {
        self.install_blocking_pre_commit_hook_with_failure(false);
    }

    fn install_blocking_failing_pre_commit_hook(&self) {
        self.install_blocking_pre_commit_hook_with_failure(true);
    }

    fn install_blocking_pre_commit_hook_with_failure(&self, fail_blocked_invocation: bool) {
        let hook = self.vault.join(".git/hooks/pre-commit");
        let blocked_exit = u8::from(fail_blocked_invocation);
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\n\
                 if test -n \"${{{HOOK_READY_ENV}:-}}\" && test -n \"${{{HOOK_RELEASE_ENV}:-}}\"; then\n\
                   : > \"${HOOK_READY_ENV}\"\n\
                   while test ! -f \"${HOOK_RELEASE_ENV}\"; do sleep 0.01; done\n\
                   exit {blocked_exit}\n\
                 fi\n\
                 exit 0\n"
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&hook).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(hook, permissions).unwrap();
    }

    fn install_staged_tree_injection_hook(&self) {
        let hook = self.vault.join(".git/hooks/pre-commit");
        fs::write(
            &hook,
            "#!/bin/sh\nprintf 'hook-owned staged payload\\n' > hook-injected.md\ngit add -- hook-injected.md\nexit 0\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&hook).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(hook, permissions).unwrap();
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

    fn item_path(&self, batch_id: &str, conflict_id: &str) -> PathBuf {
        self.vault
            .join("conflicts/batches")
            .join(batch_id)
            .join("items")
            .join(format!("{conflict_id}.md"))
    }

    fn history_dir(&self, conflict_id: &str) -> PathBuf {
        self.vault.join("conflicts/history").join(conflict_id)
    }

    fn source_path(&self, memory_id: &str) -> PathBuf {
        self.vault
            .join("memories/short")
            .join(format!("{memory_id}.md"))
    }

    fn assert_clean_and_unlocked(&self) {
        assert_eq!(self.git_ok(&["status", "--short"]), "");
        let entries = fs::read_dir(self.vault.join(".rem/tx"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert!(
            entries.is_empty(),
            "transaction residue remained: {entries:?}"
        );
    }

    fn assert_healthy(&self, conflict_id: &str) {
        let rebuilt = self.rem_ok(&["rebuild"]);
        assert!(rebuilt.contains("diagnostics=0"), "{rebuilt}");
        let doctor = self.rem_ok(&["doctor"]);
        assert!(doctor.contains("index diagnostics are clean"), "{doctor}");
        assert!(
            doctor.contains("no pending transaction journals"),
            "{doctor}"
        );
        assert!(
            !doctor.contains("warn\ttransaction lock present"),
            "{doctor}"
        );
        let history = self.rem_ok(&["conflict", "history", conflict_id]);
        assert!(history.contains(conflict_id), "{history}");
        self.assert_clean_and_unlocked();
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl DraftFixture {
    fn new(name: &str) -> Self {
        let project = TempProject::new(name);
        project.init();
        let body = format!(
            "# Concurrent batch fixture {name}\nBoth immutable originals must remain addressable."
        );
        let first_memory_id = added_id(&project.rem_ok(&["add", "--short", &body]));
        let second_memory_id = added_id(&project.rem_ok(&["add", "--short", &body]));
        let conflicts = project.rem_ok(&["conflict", "list"]);
        let conflict_id = conflict_id_for_kind(&conflicts, "exact-active-duplicate");
        let shown = project.rem_ok(&["conflict", "show", &conflict_id]);
        let evidence_hash = scalar(&shown, "evidence_hash");
        let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
        let batch_id = created_batch_id(&created);
        assert!(created.contains("items=1"), "{created}");
        project.assert_clean_and_unlocked();
        Self {
            project,
            batch_id,
            conflict_id,
            evidence_hash,
            first_memory_id,
            second_memory_id,
        }
    }

    fn manifest(
        &self,
        file_name: &str,
        actor: &str,
        decision: &str,
        keep: Option<&str>,
        reason: &str,
        risk: &str,
    ) -> PathBuf {
        let path = self.project.root.join(file_name);
        let keep = keep
            .map(|value| format!("keep = \"{value}\"\n"))
            .unwrap_or_default();
        fs::write(
            &path,
            format!(
                "version = 1\nbatch_id = \"{}\"\nrecommended_by = \"{actor}\"\n\n[[recommendations]]\nconflict_id = \"{}\"\nevidence_hash = \"{}\"\ndecision = \"{decision}\"\n{keep}reason = \"{reason}\"\nrisk = \"{risk}\"\n",
                self.batch_id, self.conflict_id, self.evidence_hash
            ),
        )
        .unwrap();
        path
    }
}

#[test]
fn identical_recommendation_processes_serialize_to_one_revision_and_one_safe_noop() {
    let fixture = DraftFixture::new("identical-recommendations");
    fixture.project.install_blocking_pre_commit_hook();
    let manifest = fixture.manifest(
        "identical.toml",
        "same-fixture-llm",
        "keep-both",
        None,
        "identical advisory",
        "uncertain",
    );
    let args = [
        "conflict",
        "batch",
        "recommend",
        fixture.batch_id.as_str(),
        "--file",
        manifest.to_str().unwrap(),
    ];
    let ready = fixture.project.root.join("identical-hook-ready");
    let release = fixture.project.root.join("identical-hook-release");
    let commits_before = fixture.project.commit_count();

    let first = fixture.project.spawn_blocked_rem(&args, &ready, &release);
    wait_for_marker(&ready, Duration::from_secs(10));
    assert!(fixture.project.vault.join(".rem/tx/active.lock").is_file());
    let second = wait_for_process(fixture.project.spawn_rem(&args), Duration::from_secs(10));
    fs::write(&release, b"release\n").unwrap();
    let first = wait_for_process(first, Duration::from_secs(15));

    assert!(
        !first.timed_out,
        "first writer timed out after hook release"
    );
    assert!(
        !second.timed_out,
        "competing writer failed to reject promptly"
    );
    assert_success(&first.output, "first identical recommendation writer");
    assert_lock_rejection(&second.output);
    assert_eq!(fixture.project.commit_count(), commits_before + 1);
    fixture.project.assert_clean_and_unlocked();

    let item_path = fixture
        .project
        .item_path(&fixture.batch_id, &fixture.conflict_id);
    let item = fs::read_to_string(&item_path).unwrap();
    assert!(item.contains("recommended_by: same-fixture-llm"), "{item}");
    assert!(item.contains("recommended_decision: keep-both"), "{item}");
    assert!(item.contains("recommendation_revision: 1"), "{item}");
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "recommended",
        "recommendation_revision",
        &[1],
    );

    let head_before_retry = fixture.project.head();
    let history_before_retry = history_documents(
        &fixture.project.history_dir(&fixture.conflict_id),
        "recommended",
    );
    let retry = fixture.project.rem_ok(&args);
    assert!(retry.contains("items=0"), "{retry}");
    assert_eq!(fixture.project.head(), head_before_retry);
    assert_eq!(
        history_documents(
            &fixture.project.history_dir(&fixture.conflict_id),
            "recommended"
        ),
        history_before_retry
    );
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "recommended",
        "recommendation_revision",
        &[1],
    );
    fixture.project.assert_healthy(&fixture.conflict_id);
}

#[test]
fn conflicting_recommendation_process_loses_nothing_and_retries_as_next_revision() {
    let fixture = DraftFixture::new("conflicting-recommendations");
    fixture.project.install_blocking_pre_commit_hook();
    let first_manifest = fixture.manifest(
        "first.toml",
        "first-fixture-llm",
        "keep-both",
        None,
        "first competing advisory",
        "normal",
    );
    let second_manifest = fixture.manifest(
        "second.toml",
        "second-fixture-llm",
        "keep-memory",
        Some(&fixture.first_memory_id),
        "conflicting competing advisory",
        "critical",
    );
    let first_args = [
        "conflict",
        "batch",
        "recommend",
        fixture.batch_id.as_str(),
        "--file",
        first_manifest.to_str().unwrap(),
    ];
    let second_args = [
        "conflict",
        "batch",
        "recommend",
        fixture.batch_id.as_str(),
        "--file",
        second_manifest.to_str().unwrap(),
    ];
    let ready = fixture.project.root.join("conflicting-hook-ready");
    let release = fixture.project.root.join("conflicting-hook-release");
    let commits_before = fixture.project.commit_count();

    let first = fixture
        .project
        .spawn_blocked_rem(&first_args, &ready, &release);
    wait_for_marker(&ready, Duration::from_secs(10));
    let second = wait_for_process(
        fixture.project.spawn_rem(&second_args),
        Duration::from_secs(10),
    );
    fs::write(&release, b"release\n").unwrap();
    let first = wait_for_process(first, Duration::from_secs(15));

    assert!(
        !first.timed_out,
        "first writer timed out after hook release"
    );
    assert!(
        !second.timed_out,
        "competing writer failed to reject promptly"
    );
    assert_success(&first.output, "first conflicting recommendation writer");
    assert_lock_rejection(&second.output);
    assert_eq!(fixture.project.commit_count(), commits_before + 1);
    fixture.project.assert_clean_and_unlocked();

    let item_path = fixture
        .project
        .item_path(&fixture.batch_id, &fixture.conflict_id);
    let first_item = fs::read_to_string(&item_path).unwrap();
    assert!(first_item.contains("recommended_by: first-fixture-llm"));
    assert!(first_item.contains("recommended_decision: keep-both"));
    assert!(first_item.contains("recommendation_revision: 1"));
    assert!(!first_item.contains("second-fixture-llm"));
    let first_history = history_documents(
        &fixture.project.history_dir(&fixture.conflict_id),
        "recommended",
    );
    assert_eq!(first_history.len(), 1, "{first_history:#?}");
    assert!(first_history[0].contains("actor: first-fixture-llm"));
    assert!(!first_history[0].contains("second-fixture-llm"));

    let retry = fixture.project.rem_ok(&second_args);
    assert!(retry.contains("items=1"), "{retry}");
    assert_eq!(fixture.project.commit_count(), commits_before + 2);
    let second_item = fs::read_to_string(&item_path).unwrap();
    assert!(second_item.contains("recommended_by: second-fixture-llm"));
    assert!(second_item.contains("recommended_decision: keep-memory"));
    assert!(
        second_item.contains(&format!("recommended_keep: {}", fixture.first_memory_id)),
        "{second_item}"
    );
    assert!(second_item.contains("recommended_risk: critical"));
    assert!(second_item.contains("recommendation_revision: 2"));
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "recommended",
        "recommendation_revision",
        &[1, 2],
    );
    let history = history_documents(
        &fixture.project.history_dir(&fixture.conflict_id),
        "recommended",
    );
    assert!(
        history
            .iter()
            .any(|raw| raw.contains("actor: first-fixture-llm"))
    );
    assert!(
        history
            .iter()
            .any(|raw| raw.contains("actor: second-fixture-llm"))
    );

    let head_before_noop = fixture.project.head();
    let noop = fixture.project.rem_ok(&second_args);
    assert!(noop.contains("items=0"), "{noop}");
    assert_eq!(fixture.project.head(), head_before_noop);
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "recommended",
        "recommendation_revision",
        &[1, 2],
    );
    fixture.project.assert_healthy(&fixture.conflict_id);
}

#[test]
fn competing_pty_human_writers_cannot_publish_partial_or_duplicate_revisions() {
    if !pty_driver_is_available() {
        eprintln!("skipping PTY concurrency test because util-linux script is not installed");
        return;
    }

    let fixture = DraftFixture::new("human-review-writers");
    fixture.project.install_blocking_pre_commit_hook();
    let ready = fixture.project.root.join("human-hook-ready");
    let release = fixture.project.root.join("human-hook-release");
    let commits_before = fixture.project.commit_count();
    let first = fixture.project.spawn_review(
        &fixture.batch_id,
        "first-fixture-human",
        None,
        "keep-both",
        Some((&ready, &release)),
    );
    wait_for_marker(&ready, Duration::from_secs(10));
    assert!(fixture.project.vault.join(".rem/tx/active.lock").is_file());

    // The first writer's files are visible while its commit hook is paused. The second
    // writer deliberately reads that in-flight revision and attempts a conflicting revisit;
    // acquiring the transaction lock must still fail before it can persist anything.
    let second = fixture.project.spawn_review(
        &fixture.batch_id,
        "second-fixture-human",
        Some(&fixture.conflict_id),
        &format!("keep {}", fixture.first_memory_id),
        None,
    );
    let second = wait_for_process(second, Duration::from_secs(10));
    fs::write(&release, b"release\n").unwrap();
    let first = wait_for_process(first, Duration::from_secs(15));

    assert!(
        !first.timed_out,
        "first PTY writer timed out after hook release"
    );
    assert!(
        !second.timed_out,
        "competing PTY writer failed to reject promptly"
    );
    assert_success(&first.output, "first PTY human writer");
    assert_lock_rejection(&second.output);
    assert_eq!(fixture.project.commit_count(), commits_before + 1);
    fixture.project.assert_clean_and_unlocked();

    let item_path = fixture
        .project
        .item_path(&fixture.batch_id, &fixture.conflict_id);
    let first_item = fs::read_to_string(&item_path).unwrap();
    assert!(first_item.contains("decision: keep-both"), "{first_item}");
    assert!(
        first_item.contains("human_decided_by: first-fixture-human"),
        "{first_item}"
    );
    assert!(first_item.contains("human_revision: 1"), "{first_item}");
    assert!(!first_item.contains("second-fixture-human"));
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "human-decided",
        "human_revision",
        &[1],
    );

    let retried = fixture.project.review_ok(
        &fixture.batch_id,
        "second-fixture-human",
        Some(&fixture.conflict_id),
        &format!("keep {}", fixture.first_memory_id),
    );
    assert!(retried.contains("decisions=1"), "{retried}");
    assert_eq!(fixture.project.commit_count(), commits_before + 2);
    let second_item = fs::read_to_string(&item_path).unwrap();
    assert!(
        second_item.contains("decision: keep-memory"),
        "{second_item}"
    );
    assert!(
        second_item.contains(&format!("keep: {}", fixture.first_memory_id)),
        "{second_item}"
    );
    assert!(
        second_item.contains("human_decided_by: second-fixture-human"),
        "{second_item}"
    );
    assert!(second_item.contains("human_revision: 2"), "{second_item}");
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "human-decided",
        "human_revision",
        &[1, 2],
    );
    let human_history = history_documents(
        &fixture.project.history_dir(&fixture.conflict_id),
        "human-decided",
    );
    assert!(
        human_history
            .iter()
            .any(|raw| raw.contains("actor: first-fixture-human"))
    );
    assert!(
        human_history
            .iter()
            .any(|raw| raw.contains("actor: second-fixture-human"))
    );
    fixture.project.assert_healthy(&fixture.conflict_id);
}

#[test]
fn stale_pty_prompt_is_rejected_by_revision_cas_without_any_side_effect() {
    if !pty_driver_is_available() {
        eprintln!("skipping PTY concurrency test because util-linux script is not installed");
        return;
    }

    let fixture = DraftFixture::new("stale-human-prompt-cas");
    let item_path = fixture
        .project
        .item_path(&fixture.batch_id, &fixture.conflict_id);
    let revision_zero_item = fs::read_to_string(&item_path).unwrap();
    assert!(
        revision_zero_item.contains("human_revision: 0"),
        "{revision_zero_item}"
    );
    assert!(
        revision_zero_item.contains("decision: null"),
        "{revision_zero_item}"
    );

    // B loads revision 0 and blocks at the prompt. No transaction has started yet, so
    // A can independently read revision 0, persist revision 1, and release its lock.
    let transcript = fixture.project.root.join("stale-reviewer-b.typescript");
    let mut stale_reviewer =
        fixture
            .project
            .spawn_waiting_review(&fixture.batch_id, "stale-fixture-human", &transcript);
    wait_for_transcript(
        &mut stale_reviewer,
        &transcript,
        "choose recommend / keep-both",
        Duration::from_secs(10),
    );
    assert!(
        !fixture.project.vault.join(".rem/tx/active.lock").exists(),
        "a reviewer waiting at the prompt must not hold the transaction lock"
    );

    let commits_before = fixture.project.commit_count();
    let first_review =
        fixture
            .project
            .review_ok(&fixture.batch_id, "fresh-fixture-human", None, "keep-both");
    assert!(first_review.contains("decisions=1"), "{first_review}");
    assert_eq!(fixture.project.commit_count(), commits_before + 1);
    fixture.project.assert_clean_and_unlocked();
    let revision_one_item = fs::read_to_string(&item_path).unwrap();
    assert!(revision_one_item.contains("decision: keep-both"));
    assert!(revision_one_item.contains("human_revision: 1"));
    assert!(revision_one_item.contains("human_decided_by: fresh-fixture-human"));
    let state_after_fresh_review = capture_vault_snapshot(&fixture);

    // Only now does stale reviewer B make its conflicting choice. The lock is free, so
    // rejection must come from the expected-revision CAS rather than lock serialization.
    send_review_choice(
        &mut stale_reviewer,
        &format!("keep {}", fixture.first_memory_id),
    );
    let stale_result = wait_for_process(stale_reviewer, Duration::from_secs(15));
    assert!(!stale_result.timed_out, "stale PTY reviewer timed out");
    assert!(
        !stale_result.output.status.success(),
        "stale reviewer unexpectedly succeeded:\n{}",
        recommendation_or_review_error(&stale_result.output)
    );
    let stale_error = recommendation_or_review_error(&stale_result.output);
    assert!(
        stale_error.contains("changed concurrently (expected revision 0, current revision 1)"),
        "{stale_error}"
    );
    assert!(stale_error.contains("rerun review"), "{stale_error}");
    assert!(
        !stale_error.contains("another rem transaction is active"),
        "the stale reviewer was rejected by the lock instead of CAS: {stale_error}"
    );
    assert_eq!(fixture.project.commit_count(), commits_before + 1);
    let state_after_stale_rejection = capture_vault_snapshot(&fixture);
    state_after_fresh_review.assert_unchanged(&state_after_stale_rejection);
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "human-decided",
        "human_revision",
        &[1],
    );
    fixture.project.assert_clean_and_unlocked();

    // A new invocation sees revision 1 and can intentionally revisit it as revision 2.
    let retried = fixture.project.review_ok(
        &fixture.batch_id,
        "stale-fixture-human",
        Some(&fixture.conflict_id),
        &format!("keep {}", fixture.first_memory_id),
    );
    assert!(retried.contains("decisions=1"), "{retried}");
    assert_eq!(fixture.project.commit_count(), commits_before + 2);
    let revision_two_item = fs::read_to_string(&item_path).unwrap();
    assert!(revision_two_item.contains("decision: keep-memory"));
    assert!(revision_two_item.contains(&format!("keep: {}", fixture.first_memory_id)));
    assert!(revision_two_item.contains("human_decided_by: stale-fixture-human"));
    assert!(revision_two_item.contains("human_revision: 2"));
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "human-decided",
        "human_revision",
        &[1, 2],
    );
    fixture.project.assert_healthy(&fixture.conflict_id);
}

#[test]
fn stale_recommend_choice_is_rejected_when_advisory_revision_changes_at_prompt() {
    if !pty_driver_is_available() {
        eprintln!("skipping recommendation CAS test because util-linux script is unavailable");
        return;
    }

    let fixture = DraftFixture::new("stale-recommendation-prompt-cas");
    let recommendation_a = fixture.manifest(
        "recommendation-a.toml",
        "first-advisory-llm",
        "keep-both",
        None,
        "first advisory visible at the prompt",
        "normal",
    );
    let imported_a = fixture.project.rem_ok(&[
        "conflict",
        "batch",
        "recommend",
        &fixture.batch_id,
        "--file",
        recommendation_a.to_str().unwrap(),
    ]);
    assert!(imported_a.contains("items=1"), "{imported_a}");
    let item_path = fixture
        .project
        .item_path(&fixture.batch_id, &fixture.conflict_id);
    let item_a = fs::read_to_string(&item_path).unwrap();
    assert!(item_a.contains("recommendation_revision: 1"), "{item_a}");
    assert!(
        item_a.contains("recommended_decision: keep-both"),
        "{item_a}"
    );
    assert!(item_a.contains("human_revision: 0"), "{item_a}");

    // The reviewer freezes recommendation A/revision 1 in its local prompt state.
    // It has not accepted anything and holds no transaction lock while waiting.
    let transcript = fixture
        .project
        .root
        .join("stale-recommendation-review.typescript");
    let mut stale_reviewer = fixture.project.spawn_waiting_review(
        &fixture.batch_id,
        "recommendation-cas-human",
        &transcript,
    );
    wait_for_transcript(
        &mut stale_reviewer,
        &transcript,
        "choose recommend / keep-both",
        Duration::from_secs(10),
    );
    let prompt = fs::read_to_string(&transcript).unwrap();
    assert!(prompt.contains("recommendation: keep-both"), "{prompt}");
    assert!(
        prompt.contains("first advisory visible at the prompt"),
        "{prompt}"
    );
    assert!(!fixture.project.vault.join(".rem/tx/active.lock").exists());

    // Another process replaces the advisory with incompatible recommendation B/revision 2.
    let recommendation_b = fixture.manifest(
        "recommendation-b.toml",
        "second-advisory-llm",
        "keep-memory",
        Some(&fixture.first_memory_id),
        "new advisory imported while the human was reading",
        "critical",
    );
    let imported_b = fixture.project.rem_ok(&[
        "conflict",
        "batch",
        "recommend",
        &fixture.batch_id,
        "--file",
        recommendation_b.to_str().unwrap(),
    ]);
    assert!(imported_b.contains("items=1"), "{imported_b}");
    let item_b = fs::read_to_string(&item_path).unwrap();
    assert!(item_b.contains("recommendation_revision: 2"), "{item_b}");
    assert!(
        item_b.contains("recommended_decision: keep-memory"),
        "{item_b}"
    );
    assert!(
        item_b.contains("recommended_by: second-advisory-llm"),
        "{item_b}"
    );
    assert!(item_b.contains("decision: null"), "{item_b}");
    let state_after_recommendation_b = capture_vault_snapshot(&fixture);

    // `recommend` refers to the stale recommendation A object held by the prompt. Even
    // though the transaction lock is free, recommendation-revision CAS must reject it.
    send_review_choice(&mut stale_reviewer, "recommend");
    let stale_result = wait_for_process(stale_reviewer, Duration::from_secs(15));
    assert!(
        !stale_result.timed_out,
        "stale recommendation review timed out"
    );
    assert!(
        !stale_result.output.status.success(),
        "stale recommendation unexpectedly became a human decision:\n{}",
        recommendation_or_review_error(&stale_result.output)
    );
    let stale_error = recommendation_or_review_error(&stale_result.output);
    assert!(
        stale_error.contains("recommendation for conflict")
            && stale_error
                .contains("changed concurrently (expected revision 1, current revision 2)"),
        "{stale_error}"
    );
    assert!(stale_error.contains("rerun review"), "{stale_error}");
    assert!(!stale_error.contains("another rem transaction is active"));
    let state_after_stale_rejection = capture_vault_snapshot(&fixture);
    state_after_recommendation_b.assert_unchanged(&state_after_stale_rejection);
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "recommended",
        "recommendation_revision",
        &[1, 2],
    );
    assert!(
        history_documents(
            &fixture.project.history_dir(&fixture.conflict_id),
            "human-decided"
        )
        .is_empty()
    );

    // A fresh prompt sees recommendation B/revision 2 and may explicitly accept it.
    let fresh_review = fixture.project.review_ok(
        &fixture.batch_id,
        "recommendation-cas-human",
        None,
        "recommend",
    );
    assert!(fresh_review.contains("decisions=1"), "{fresh_review}");
    let reviewed_item = fs::read_to_string(&item_path).unwrap();
    assert!(reviewed_item.contains("recommendation_revision: 2"));
    assert!(reviewed_item.contains("decision: keep-memory"));
    assert!(reviewed_item.contains(&format!("keep: {}", fixture.first_memory_id)));
    assert!(reviewed_item.contains("human_revision: 1"));
    assert!(reviewed_item.contains("human_decided_by: recommendation-cas-human"));
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "human-decided",
        "human_revision",
        &[1],
    );
    fixture.project.assert_healthy(&fixture.conflict_id);
}

#[test]
fn inflight_applied_retry_is_locked_then_failed_apply_rolls_back_exactly() {
    if !pty_driver_is_available() {
        eprintln!("skipping apply concurrency test because util-linux script is not installed");
        return;
    }

    let fixture = DraftFixture::new("inflight-applied-retry");
    let reviewed = fixture.project.review_ok(
        &fixture.batch_id,
        "apply-fixture-human",
        None,
        &format!("keep {}", fixture.first_memory_id),
    );
    assert!(reviewed.contains("decisions=1"), "{reviewed}");
    let plan = fixture
        .project
        .rem_ok(&["conflict", "batch", "plan", &fixture.batch_id]);
    let digest = scalar(&plan, "review_digest");
    let ready_status = fixture
        .project
        .rem_ok(&["conflict", "batch", "status", &fixture.batch_id]);
    assert!(ready_status.contains("state: draft"), "{ready_status}");
    assert!(ready_status.contains("ready: true"), "{ready_status}");
    assert!(ready_status.contains(&format!("review_digest: {digest}")));
    let ready_baseline = capture_vault_snapshot(&fixture);
    assert!(ready_baseline.current_conflict.is_none());
    assert!(ready_baseline.transaction_entries.is_empty());
    let commits_before_apply = fixture.project.commit_count();
    let first_source_before =
        fs::read(fixture.project.source_path(&fixture.first_memory_id)).unwrap();
    let second_source_before =
        fs::read(fixture.project.source_path(&fixture.second_memory_id)).unwrap();

    fixture.project.install_blocking_failing_pre_commit_hook();
    let apply_args = [
        "conflict",
        "batch",
        "apply",
        fixture.batch_id.as_str(),
        "--approve",
        digest.as_str(),
        "--approver",
        "apply-fixture-approver",
    ];
    let ready = fixture.project.root.join("failed-apply-hook-ready");
    let release = fixture.project.root.join("failed-apply-hook-release");
    let first_apply = fixture
        .project
        .spawn_blocked_rem(&apply_args, &ready, &release);
    wait_for_marker(&ready, Duration::from_secs(10));
    assert!(fixture.project.vault.join(".rem/tx/active.lock").is_file());

    // The worktree now advertises `applied`, but that state is only staged and the
    // transaction can still roll back. A same-digest retry must acquire the read lock
    // before trusting it and therefore reject instead of printing a false no-op.
    let inflight_batch = fs::read_to_string(
        fixture
            .project
            .vault
            .join("conflicts/batches")
            .join(&fixture.batch_id)
            .join("batch.md"),
    )
    .unwrap();
    assert!(
        inflight_batch.contains("state: applied"),
        "{inflight_batch}"
    );
    assert!(
        !fixture
            .project
            .source_path(&fixture.second_memory_id)
            .exists(),
        "apply did not reach its source mutation before the blocking hook"
    );
    assert!(
        fixture
            .project
            .vault
            .join("archive")
            .join(format!("{}.md", fixture.second_memory_id))
            .is_file()
    );
    let retry_while_inflight = wait_for_process(
        fixture.project.spawn_rem(&apply_args),
        Duration::from_secs(10),
    );
    fs::write(&release, b"release\n").unwrap();
    let failed_apply = wait_for_process(first_apply, Duration::from_secs(15));

    assert!(
        !retry_while_inflight.timed_out,
        "same-digest in-flight retry did not reject promptly"
    );
    assert_lock_rejection(&retry_while_inflight.output);
    let retry_error = recommendation_or_review_error(&retry_while_inflight.output);
    assert!(!retry_error.contains("no-op"), "{retry_error}");
    assert!(
        !failed_apply.timed_out,
        "failed apply did not finish rollback"
    );
    assert!(
        !failed_apply.output.status.success(),
        "failing pre-commit hook unexpectedly allowed apply:\n{}",
        recommendation_or_review_error(&failed_apply.output)
    );
    let failed_apply_error = recommendation_or_review_error(&failed_apply.output);
    assert!(
        failed_apply_error.contains("git commit"),
        "{failed_apply_error}"
    );

    assert_eq!(fixture.project.commit_count(), commits_before_apply);
    let after_failed_apply = capture_vault_snapshot(&fixture);
    ready_baseline.assert_unchanged(&after_failed_apply);
    fixture.project.assert_clean_and_unlocked();
    let restored_status =
        fixture
            .project
            .rem_ok(&["conflict", "batch", "status", &fixture.batch_id]);
    assert!(
        restored_status.contains("state: draft"),
        "{restored_status}"
    );
    assert!(restored_status.contains("ready: true"), "{restored_status}");
    assert!(restored_status.contains(&format!("review_digest: {digest}")));
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "human-decided",
        "human_revision",
        &[1],
    );

    // Without the hook-control environment, the same hook exits successfully. The
    // recovered ready batch now applies once, and only then is same-digest retry a no-op.
    let applied = fixture.project.rem_ok(&apply_args);
    assert!(
        applied.contains(&format!("applied {}", fixture.batch_id)),
        "{applied}"
    );
    assert!(
        applied.contains(&format!("review_digest={digest}")),
        "{applied}"
    );
    assert_eq!(fixture.project.commit_count(), commits_before_apply + 1);
    assert_eq!(
        fs::read(fixture.project.source_path(&fixture.first_memory_id)).unwrap(),
        first_source_before
    );
    assert!(
        !fixture
            .project
            .source_path(&fixture.second_memory_id)
            .exists()
    );
    let archived_source = fs::read(
        fixture
            .project
            .vault
            .join("archive")
            .join(format!("{}.md", fixture.second_memory_id)),
    )
    .unwrap();
    assert_eq!(
        markdown_body(&archived_source),
        markdown_body(&second_source_before),
        "successful apply changed the archived original body"
    );
    let archived_source_text = String::from_utf8_lossy(&archived_source);
    assert!(archived_source_text.contains(&format!("id: {}", fixture.second_memory_id)));
    assert!(archived_source_text.contains("status: archived"));
    let applied_status =
        fixture
            .project
            .rem_ok(&["conflict", "batch", "status", &fixture.batch_id]);
    assert!(
        applied_status.contains("state: applied"),
        "{applied_status}"
    );
    let applied_snapshot = capture_vault_snapshot(&fixture);
    let retry_head = fixture.project.head();
    let retry_commit_count = fixture.project.commit_count();

    let true_noop = fixture.project.rem_ok(&apply_args);
    assert!(
        true_noop.contains(&format!("no-op {}", fixture.batch_id)),
        "{true_noop}"
    );
    assert!(
        true_noop.contains(&format!("review_digest={digest}")),
        "{true_noop}"
    );
    assert_eq!(fixture.project.head(), retry_head);
    assert_eq!(fixture.project.commit_count(), retry_commit_count);
    let after_true_noop = capture_vault_snapshot(&fixture);
    applied_snapshot.assert_unchanged(&after_true_noop);
    assert_eq!(
        history_documents(
            &fixture.project.history_dir(&fixture.conflict_id),
            "applied"
        )
        .len(),
        1
    );
    fixture.project.assert_healthy(&fixture.conflict_id);
}

#[test]
fn staged_tree_injection_from_successful_hook_aborts_apply_and_restores_ready_state() {
    if !pty_driver_is_available() {
        eprintln!("skipping staged-tree injection test because util-linux script is unavailable");
        return;
    }

    let fixture = DraftFixture::new("staged-tree-injection");
    let reviewed = fixture.project.review_ok(
        &fixture.batch_id,
        "tree-fixture-human",
        None,
        &format!("keep {}", fixture.first_memory_id),
    );
    assert!(reviewed.contains("decisions=1"), "{reviewed}");
    let plan = fixture
        .project
        .rem_ok(&["conflict", "batch", "plan", &fixture.batch_id]);
    let digest = scalar(&plan, "review_digest");
    let commits_before = fixture.project.commit_count();
    let ready_baseline = capture_vault_snapshot(&fixture);
    assert!(ready_baseline.git_status.is_empty());
    assert!(ready_baseline.transaction_entries.is_empty());
    fixture.project.install_staged_tree_injection_hook();

    let injected_apply = fixture.project.rem(&[
        "conflict",
        "batch",
        "apply",
        &fixture.batch_id,
        "--approve",
        &digest,
        "--approver",
        "tree-fixture-approver",
    ]);
    assert!(
        !injected_apply.status.success(),
        "staged-tree injection unexpectedly succeeded:\n{}",
        recommendation_or_review_error(&injected_apply)
    );
    let error = recommendation_or_review_error(&injected_apply);
    assert!(
        error.contains("Git hooks changed the commit or commit topology"),
        "{error}"
    );
    assert!(error.contains("transaction will roll back"), "{error}");
    assert_eq!(fixture.project.commit_count(), commits_before);
    assert!(
        !fixture.project.vault.join("hook-injected.md").exists(),
        "rollback retained the hook-injected vault file"
    );

    let after_injected_apply = capture_vault_snapshot(&fixture);
    ready_baseline.assert_unchanged(&after_injected_apply);
    fixture.project.assert_clean_and_unlocked();
    let status = fixture
        .project
        .rem_ok(&["conflict", "batch", "status", &fixture.batch_id]);
    assert!(status.contains("state: draft"), "{status}");
    assert!(status.contains("ready: true"), "{status}");
    assert!(
        status.contains(&format!("review_digest: {digest}")),
        "{status}"
    );
    assert_eq!(
        history_documents(
            &fixture.project.history_dir(&fixture.conflict_id),
            "applied"
        )
        .len(),
        0
    );
    assert_revision_sequence(
        &fixture.project.history_dir(&fixture.conflict_id),
        "human-decided",
        "human_revision",
        &[1],
    );
    fixture.project.assert_healthy(&fixture.conflict_id);
}

fn capture_vault_snapshot(fixture: &DraftFixture) -> VaultSnapshot {
    let batch_dir = fixture
        .project
        .vault
        .join("conflicts/batches")
        .join(&fixture.batch_id);
    let sources = source_tree_snapshot(&fixture.project);
    let mut transaction_entries = fs::read_dir(fixture.project.vault.join(".rem/tx"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    transaction_entries.sort();
    VaultSnapshot {
        head: fixture.project.head(),
        batch: fs::read(batch_dir.join("batch.md")).unwrap(),
        item: fs::read(
            fixture
                .project
                .item_path(&fixture.batch_id, &fixture.conflict_id),
        )
        .unwrap(),
        current_conflict: read_optional_file(
            &fixture
                .project
                .vault
                .join("conflicts")
                .join(format!("{}.md", fixture.conflict_id)),
        ),
        history: directory_file_snapshot(&fixture.project.history_dir(&fixture.conflict_id)),
        index: fs::read(fixture.project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        sources,
        git_status: fixture.project.git_ok(&["status", "--short"]),
        git_index_tree: fixture.project.git_ok(&["write-tree"]).trim().to_string(),
        transaction_entries,
    }
}

fn source_tree_snapshot(project: &TempProject) -> Vec<(String, Vec<u8>)> {
    let mut snapshot = Vec::new();
    for relative_dir in ["memories/short", "memories/long", "archive"] {
        let directory = project.vault.join(relative_dir);
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if !path.is_file() {
                continue;
            }
            let relative = path
                .strip_prefix(&project.vault)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            snapshot.push((relative, fs::read(path).unwrap()));
        }
    }
    snapshot.sort_by(|left, right| left.0.cmp(&right.0));
    snapshot
}

fn read_optional_file(path: &Path) -> Option<Vec<u8>> {
    match fs::read(path) {
        Ok(raw) => Some(raw),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => panic!("failed to read {}: {err}", path.display()),
    }
}

fn markdown_body(raw: &[u8]) -> &str {
    let document = std::str::from_utf8(raw).unwrap();
    let remainder = document
        .strip_prefix("---\n")
        .unwrap_or_else(|| panic!("missing frontmatter opener in {document:?}"));
    remainder
        .split_once("\n---\n")
        .unwrap_or_else(|| panic!("missing frontmatter closer in {document:?}"))
        .1
}

fn directory_file_snapshot(directory: &Path) -> Vec<(String, Vec<u8>)> {
    let mut snapshot = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, fs::read(path).unwrap())
        })
        .collect::<Vec<_>>();
    snapshot.sort_by(|left, right| left.0.cmp(&right.0));
    snapshot
}

fn send_review_choice(child: &mut Child, choice: &str) {
    use std::io::Write;

    writeln!(child.stdin.as_mut().unwrap(), "{choice}").unwrap();
    drop(child.stdin.take());
}

fn recommendation_or_review_error(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_lock_rejection(output: &Output) {
    assert!(
        !output.status.success(),
        "competing writer unexpectedly succeeded:\n{}",
        recommendation_or_review_error(output)
    );
    let error = recommendation_or_review_error(output);
    assert!(
        error.contains("another rem transaction is active or a stale lock remains"),
        "competing writer did not fail at the transaction lock:\n{error}"
    );
    assert!(error.contains("rem recover"), "{error}");
}

fn wait_for_process(mut child: Child, timeout: Duration) -> WaitedOutput {
    let started = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return WaitedOutput {
                output: child.wait_with_output().unwrap(),
                timed_out: false,
            };
        }
        if started.elapsed() >= timeout {
            child.kill().unwrap();
            return WaitedOutput {
                output: child.wait_with_output().unwrap(),
                timed_out: true,
            };
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_marker(path: &Path, timeout: Duration) {
    let started = Instant::now();
    while !path.is_file() {
        assert!(
            started.elapsed() < timeout,
            "timed out waiting for concurrency hook marker {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_transcript(child: &mut Child, path: &Path, needle: &str, timeout: Duration) {
    let started = Instant::now();
    loop {
        let transcript = fs::read_to_string(path).unwrap_or_default();
        if transcript.contains(needle) {
            return;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "PTY reviewer exited with {status} before prompt appeared; transcript:\n{transcript}"
            );
        }
        if started.elapsed() >= timeout {
            child.kill().unwrap();
            let _ = child.wait();
            panic!(
                "timed out waiting for prompt {needle:?} in transcript {}:\n{transcript}",
                path.display()
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn history_documents(directory: &Path, event: &str) -> Vec<String> {
    let mut paths = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "md"))
        .collect::<Vec<_>>();
    paths.sort();
    paths
        .into_iter()
        .map(|path| fs::read_to_string(path).unwrap())
        .filter(|raw| raw.contains(&format!("event: {event}")))
        .collect()
}

fn assert_revision_sequence(directory: &Path, event: &str, key: &str, expected: &[u64]) {
    let documents = history_documents(directory, event);
    let mut revisions = documents
        .iter()
        .map(|raw| scalar(raw, key).parse::<u64>().unwrap())
        .collect::<Vec<_>>();
    revisions.sort_unstable();
    assert_eq!(revisions, expected, "history: {documents:#?}");
    let unique = revisions.iter().copied().collect::<BTreeSet<_>>();
    assert_eq!(unique.len(), revisions.len(), "duplicate revisions found");
}

fn pty_driver_is_available() -> bool {
    Command::new("script")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn added_id(output: &str) -> String {
    output.split_whitespace().last().unwrap().to_string()
}

fn conflict_id_for_kind(output: &str, kind: &str) -> String {
    output
        .lines()
        .find(|line| line.contains(&format!("\t{kind}\t")))
        .and_then(|line| line.split('\t').next())
        .unwrap_or_else(|| panic!("missing conflict kind {kind:?} in {output:?}"))
        .to_string()
}

fn created_batch_id(output: &str) -> String {
    output
        .split_whitespace()
        .find(|value| value.starts_with("batch-"))
        .unwrap_or_else(|| panic!("missing batch id in output {output:?}"))
        .to_string()
}

fn scalar(output: &str, key: &str) -> String {
    output
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{key}: ")))
        .unwrap_or_else(|| panic!("missing {key:?} in output {output:?}"))
        .to_string()
}
