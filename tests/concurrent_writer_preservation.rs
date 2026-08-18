#![cfg(unix)]

mod support;

use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{Seek, SeekFrom, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use sha2::{Digest, Sha256};
use support::{
    approval::{TestApprovalSigner, run_signer_process_if_requested},
    pty::{PtyCommand, run_lines},
};

#[test]
fn approval_signer_process() {
    run_signer_process_if_requested();
}

const FAILPOINT_ENV: &str = "REM_TEST_TRANSACTION_FAILPOINT";

struct Project {
    root: PathBuf,
    rem_home: PathBuf,
    vault: PathBuf,
}

impl Project {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rem-concurrent-writer-{name}-{}-{nonce}",
            std::process::id()
        ));
        let rem_home = root.join("home");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        Self {
            root,
            rem_home,
            vault,
        }
    }

    fn init(&self) {
        self.git_ok(&["init"]);
        self.git_ok(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example/rem-concurrent-writer-test.git",
        ]);
        self.rem_ok(&[
            "init",
            "--root",
            self.vault.to_str().unwrap(),
            "--storage",
            "local",
        ]);
        self.assert_no_transaction_residue();
        self.assert_no_recovery_conflicts();
        assert_eq!(self.git_ok(&["status", "--short"]), "");
    }

    fn rem(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env_remove(FAILPOINT_ENV)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_at_failpoint(&self, failpoint: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env(FAILPOINT_ENV, failpoint)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_with_env(&self, args: &[&str], key: &str, value: &Path) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env(key, value)
            .env_remove(FAILPOINT_ENV)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_with_two_paths(
        &self,
        args: &[&str],
        first: (&str, &Path),
        second: (&str, &Path),
    ) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env(first.0, first.1)
            .env(second.0, second.1)
            .env_remove(FAILPOINT_ENV)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_with_env_at_failpoint(
        &self,
        failpoint: &str,
        args: &[&str],
        key: &str,
        value: &Path,
    ) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env(key, value)
            .env(FAILPOINT_ENV, failpoint)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_with_transaction_hook(&self, args: &[&str], hook: &str, command: &Path) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env("REM_TEST_TRANSACTION_HOOK", hook)
            .env("REM_TEST_TRANSACTION_HOOK_COMMAND", command)
            .env_remove(FAILPOINT_ENV)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_with_transaction_hook_at_failpoint(
        &self,
        args: &[&str],
        hook: &str,
        command: &Path,
        failpoint: &str,
    ) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env("REM_TEST_TRANSACTION_HOOK", hook)
            .env("REM_TEST_TRANSACTION_HOOK_COMMAND", command)
            .env(FAILPOINT_ENV, failpoint)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_with_editor_and_transaction_hook(
        &self,
        args: &[&str],
        editor: &Path,
        hook: &str,
        command: &Path,
    ) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env("EDITOR", editor)
            .env("REM_TEST_TRANSACTION_HOOK", hook)
            .env("REM_TEST_TRANSACTION_HOOK_COMMAND", command)
            .env_remove(FAILPOINT_ENV)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_ok(&self, args: &[&str]) -> String {
        let output = self.rem(args);
        assert!(
            output.status.success(),
            "rem command failed: {args:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn enroll_approval(&self) {
        let args = TestApprovalSigner::ensure_in(&self.root).enroll_args();
        let borrowed = args.iter().map(String::as_str).collect::<Vec<_>>();
        self.rem_ok(&borrowed);
    }

    fn review_conflict_batch(&self, batch_id: &str, choice: &str) -> Output {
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
                "prepared-aba-reviewer",
            ])
            .env("REM_HOME", &self.rem_home)
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("FORCE_COLOR")
            .current_dir(&self.root);
        command.args(TestApprovalSigner::ensure_in(&self.root).signing_args());
        run_lines(command, [choice], Duration::from_secs(30))
    }

    fn git(&self, args: &[&str]) -> Output {
        Command::new("git")
            .arg("-C")
            .arg(&self.vault)
            .args(args)
            .output()
            .unwrap()
    }

    fn git_ok(&self, args: &[&str]) -> String {
        let output = self.git(args);
        assert!(
            output.status.success(),
            "git command failed: {args:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn head(&self) -> String {
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_owned()
    }

    fn index_path(&self) -> PathBuf {
        self.vault.join(".rem/cache/index.sqlite")
    }

    fn transaction_root(&self) -> PathBuf {
        self.vault.join(".rem/tx")
    }

    fn pending_journal(&self) -> PathBuf {
        let journals = self.pending_journals();
        assert_eq!(journals.len(), 1, "expected one journal: {journals:?}");
        journals.into_iter().next().unwrap()
    }

    fn pending_journals(&self) -> Vec<PathBuf> {
        let mut paths = fs::read_dir(self.transaction_root())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    fn recovery_root(&self) -> PathBuf {
        self.vault.join(".rem/recovery-conflicts")
    }

    fn retained_root(&self) -> PathBuf {
        self.vault.join(".rem/retained-quarantines")
    }

    fn artifact_for(&self, journal: &Path, relative: &str) -> PathBuf {
        let transaction_id = journal.file_name().unwrap();
        self.recovery_root()
            .join(transaction_id)
            .join(sha256(relative.as_bytes()))
    }

    fn install_hook(&self, name: &str, body: &str) {
        let hook = self.vault.join(".git/hooks").join(name);
        fs::write(&hook, body).unwrap();
        let mut permissions = fs::metadata(&hook).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(hook, permissions).unwrap();
    }

    fn write_executable(&self, name: &str, body: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::write(&path, body).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).unwrap();
        path
    }

    fn permit_recovery_after_observed_child_exit(&self) {
        #[cfg(not(target_os = "linux"))]
        fs::remove_file(self.transaction_root().join("active.lock")).unwrap();
    }

    fn assert_head_and_git_index(&self, head_before: &str) {
        assert_eq!(self.head(), head_before, "rollback moved the original HEAD");
        let head_tree = self.git_ok(&["rev-parse", "HEAD^{tree}"]);
        let index_tree = self.git_ok(&["write-tree"]);
        assert_eq!(
            index_tree.trim(),
            head_tree.trim(),
            "external bytes leaked into the Git index"
        );
        assert_eq!(
            self.git_ok(&["ls-files", "--", ".rem/recovery-conflicts"]),
            "",
            "recovery evidence entered the Git index"
        );
    }

    fn assert_no_transaction_residue(&self) {
        let entries = fs::read_dir(self.transaction_root())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert!(
            entries.is_empty(),
            "transaction residue remains: {entries:?}"
        );
    }

    fn assert_no_recovery_conflicts(&self) {
        match fs::read_dir(self.recovery_root()) {
            Ok(mut entries) => assert!(entries.next().is_none(), "unexpected recovery conflict"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => panic!("failed to inspect recovery conflicts: {err}"),
        }
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Clone, Copy)]
enum ExpectedState<'a> {
    Absent,
    Regular { bytes: &'a [u8], executable: bool },
    Symlink(&'a [u8]),
    Directory,
    Other,
}

struct PreopenedWriter {
    worker: Option<thread::JoinHandle<()>>,
    release_one: PathBuf,
    done_one: PathBuf,
    release_two: PathBuf,
    done_two: PathBuf,
    finished: bool,
}

impl PreopenedWriter {
    fn spawn(
        project: &Project,
        name: &str,
        target: &Path,
        phase_one: &[u8],
        phase_two: &[u8],
    ) -> Self {
        assert_eq!(
            phase_one.len(),
            phase_two.len(),
            "held-writer phases must use equal-length exact images"
        );
        let phase_one_payload = project.root.join(format!("{name}-phase-one.bin"));
        let phase_two_payload = project.root.join(format!("{name}-phase-two.bin"));
        let ready = project.root.join(format!("{name}-ready"));
        let release_one = project.root.join(format!("{name}-release-one"));
        let done_one = project.root.join(format!("{name}-done-one"));
        let release_two = project.root.join(format!("{name}-release-two"));
        let done_two = project.root.join(format!("{name}-done-two"));
        fs::write(&phase_one_payload, phase_one).unwrap();
        fs::write(&phase_two_payload, phase_two).unwrap();
        let target = target.to_path_buf();
        let ready_for_worker = ready.clone();
        let release_one_for_worker = release_one.clone();
        let done_one_for_worker = done_one.clone();
        let release_two_for_worker = release_two.clone();
        let done_two_for_worker = done_two.clone();
        let worker = thread::spawn(move || {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&target)
                .unwrap();
            fs::write(&ready_for_worker, b"ready\n").unwrap();
            wait_for_path(&release_one_for_worker);
            let phase_one = fs::read(phase_one_payload).unwrap();
            file.seek(SeekFrom::Start(0)).unwrap();
            file.write_all(&phase_one).unwrap();
            file.set_len(phase_one.len() as u64).unwrap();
            file.sync_all().unwrap();
            fs::write(&done_one_for_worker, b"done\n").unwrap();
            wait_for_path(&release_two_for_worker);
            let phase_two = fs::read(phase_two_payload).unwrap();
            file.seek(SeekFrom::Start(0)).unwrap();
            file.write_all(&phase_two).unwrap();
            file.set_len(phase_two.len() as u64).unwrap();
            file.sync_all().unwrap();
            fs::write(&done_two_for_worker, b"done\n").unwrap();
        });
        wait_for_path(&ready);
        Self {
            worker: Some(worker),
            release_one,
            done_one,
            release_two,
            done_two,
            finished: false,
        }
    }

    fn release_callback(&self, project: &Project, name: &str, hook: &str) -> PathBuf {
        project.write_executable(
            name,
            &format!(
                "#!/bin/sh\ntest \"$1\" = '{}' || exit 76\nprintf '%s' release > '{}'\ni=0\nwhile test ! -f '{}'; do i=$((i + 1)); test \"$i\" -lt 1000 || exit 77; sleep 0.01; done\n",
                hook,
                self.release_one.display(),
                self.done_one.display(),
            ),
        )
    }

    fn finish_second_write(&mut self) {
        fs::write(&self.release_two, b"release\n").unwrap();
        wait_for_path(&self.done_two);
        self.worker.take().unwrap().join().unwrap();
        self.finished = true;
    }
}

impl Drop for PreopenedWriter {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let _ = fs::write(&self.release_one, b"release after fixture failure\n");
        let _ = fs::write(&self.release_two, b"release after fixture failure\n");
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[test]
fn owned_modify_divergence_preserves_baseline_transaction_and_external_bytes() {
    let project = Project::new("owned-modify");
    project.init();
    let id = added_id(&project.rem_ok(&["add", "--short", "# Baseline\nbaseline-owned-modify"]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    let external = b"external editor bytes: owned modify\n";
    project.install_hook(
        "pre-commit",
        &format!(
            "#!/bin/sh\ncp '{relative}' .git/rem-transaction-capture\nprintf '%s' 'external editor bytes: owned modify\n' > '{relative}'\nexit 0\n"
        ),
    );

    let output = project.rem(&[
        "update",
        &id,
        "# Transaction update\ntransaction-owned-modify",
    ]);
    assert_recovery_conflict_failure(&output, &relative);
    let transaction = fs::read(project.vault.join(".git/rem-transaction-capture")).unwrap();
    assert!(bytes_contain(&transaction, b"transaction-owned-modify"));
    assert_eq!(fs::read(&path).unwrap(), external);
    assert_file_bytes(&project.index_path(), &index_before, "SQLite rollback");
    project.assert_head_and_git_index(&head_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);

    let journal = project.pending_journal();
    let artifact = project.artifact_for(&journal, &relative);
    assert_conflict_artifact(
        &artifact,
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn concurrent_writer_restoring_exact_baseline_is_idempotent_not_a_recovery_conflict() {
    let project = Project::new("baseline-idempotent");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Idempotent baseline\nexact baseline bytes",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    fs::write(project.vault.join(".git/rem-baseline-copy"), &baseline).unwrap();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    project.install_hook(
        "pre-commit",
        &format!("#!/bin/sh\ncp .git/rem-baseline-copy '{relative}'\nexit 0\n"),
    );

    let output = project.rem(&[
        "update",
        &id,
        "# Idempotent transaction\nwill be restored to baseline",
    ]);
    assert!(!output.status.success(), "hook-diverged command succeeded");
    let error = output_text(&output);
    assert!(
        !error.contains("recovery conflict"),
        "C == B was incorrectly classified as a conflict: {error}"
    );
    assert_eq!(fs::read(&path).unwrap(), baseline);
    assert_file_bytes(&project.index_path(), &index_before, "SQLite rollback");
    project.assert_head_and_git_index(&head_before);
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
    assert_eq!(project.git_ok(&["status", "--short"]), "");
}

#[test]
fn editor_side_effect_before_write_set_seal_is_external_not_transaction_owned() {
    let project = Project::new("editor-side-effect");
    project.init();
    let id =
        added_id(&project.rem_ok(&["add", "--short", "# Editor baseline\noriginal editor body"]));
    let owned_relative = format!("memories/short/{id}.md");
    let owned_path = project.vault.join(&owned_relative);
    let baseline = fs::read(&owned_path).unwrap();
    let head_before = project.head();
    let reflog_before = project.git_ok(&["reflog", "--format=%H"]);
    let index_before = fs::read(project.index_path()).unwrap();
    let external_relative = "editor-side-effect.md";
    let external = b"external editor side effect before seal\n";
    let editor = project.root.join("adversarial-editor.sh");
    fs::write(
        &editor,
        format!(
            "#!/bin/sh\nprintf '\\neditor-owned-body-change\\n' >> \"$1\"\nprintf '%s' 'external editor side effect before seal\n' > '{}/editor-side-effect.md'\n",
            project.vault.display()
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&editor).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&editor, permissions).unwrap();

    let output = project.rem_with_env(&["edit", &id], "EDITOR", &editor);
    assert_recovery_conflict_failure(&output, external_relative);
    assert_eq!(fs::read(&owned_path).unwrap(), baseline);
    assert_eq!(
        fs::read(project.vault.join(external_relative)).unwrap(),
        external
    );
    assert_file_bytes(&project.index_path(), &index_before, "SQLite rollback");
    project.assert_head_and_git_index(&head_before);
    assert_eq!(
        project.git_ok(&["reflog", "--format=%H"]),
        reflog_before,
        "pre-seal external bytes reached a commit/ref update"
    );
    assert_eq!(
        git_object(&project, &format!("HEAD:{owned_relative}")),
        baseline
    );
    assert_git_path_absent(&project, external_relative);
    assert!(!git_log_all(&project).contains("external editor side effect before seal"));

    let journal = project.pending_journal();
    assert_conflict_artifact(
        &project.artifact_for(&journal, external_relative),
        external_relative,
        ExpectedState::Absent,
        ExpectedState::Absent,
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn editor_modification_of_unrelated_tracked_path_keeps_baseline_as_transaction_image() {
    let project = Project::new("editor-unrelated-modify");
    project.init();
    let id =
        added_id(&project.rem_ok(&["add", "--short", "# Editor tracked baseline\nowned target"]));
    let owned_relative = format!("memories/short/{id}.md");
    let owned_path = project.vault.join(&owned_relative);
    let owned_baseline = fs::read(&owned_path).unwrap();
    let unrelated_relative = "unrelated-tracked.md";
    let unrelated_baseline = b"tracked unrelated baseline\n";
    fs::write(project.vault.join(unrelated_relative), unrelated_baseline).unwrap();
    project.git_ok(&["add", "--", unrelated_relative]);
    project.git_ok(&[
        "-c",
        "user.name=external-fixture",
        "-c",
        "user.email=external-fixture@example.invalid",
        "commit",
        "-m",
        "add unrelated tracked fixture",
    ]);
    let head_before = project.head();
    let reflog_before = project.git_ok(&["reflog", "--format=%H"]);
    let index_before = fs::read(project.index_path()).unwrap();
    let external = b"external editor changed unrelated tracked path\n";
    let editor = project.root.join("adversarial-tracked-editor.sh");
    fs::write(
        &editor,
        format!(
            "#!/bin/sh\nprintf '\\nowned-editor-change\\n' >> \"$1\"\nprintf '%s' 'external editor changed unrelated tracked path\n' > '{}/unrelated-tracked.md'\n",
            project.vault.display()
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&editor).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&editor, permissions).unwrap();

    let output = project.rem_with_env(&["edit", &id], "EDITOR", &editor);
    assert_recovery_conflict_failure(&output, unrelated_relative);
    assert_eq!(fs::read(&owned_path).unwrap(), owned_baseline);
    assert_eq!(
        fs::read(project.vault.join(unrelated_relative)).unwrap(),
        external
    );
    assert_file_bytes(&project.index_path(), &index_before, "SQLite rollback");
    project.assert_head_and_git_index(&head_before);
    assert_eq!(
        project.git_ok(&["reflog", "--format=%H"]),
        reflog_before,
        "pre-seal unrelated modification reached a commit/ref update"
    );
    assert_eq!(
        git_object(&project, &format!("HEAD:{unrelated_relative}")),
        unrelated_baseline
    );
    assert!(!git_log_all(&project).contains("external editor changed unrelated tracked path"));
    assert_eq!(
        git_object(&project, &format!(":{unrelated_relative}")),
        unrelated_baseline
    );

    let journal = project.pending_journal();
    assert_conflict_artifact(
        &project.artifact_for(&journal, unrelated_relative),
        unrelated_relative,
        ExpectedState::Regular {
            bytes: unrelated_baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: unrelated_baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn editor_time_intermediate_memory_directory_swap_never_creates_outside_subdirectories() {
    let project = Project::new("editor-intermediate-memory-symlink-swap");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Editor ancestry baseline\nintermediate directories remain vault anchored",
    ]));
    let relative = format!("memories/short/{id}.md");
    let baseline = fs::read(project.vault.join(&relative)).unwrap();
    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();
    let displaced = project.root.join("displaced-memories-tree");
    let outside = project.root.join("outside-editor-parent");
    fs::create_dir(&outside).unwrap();
    let sentinel = outside.join("sentinel.bin");
    let sentinel_bytes = b"outside editor sentinel remains exact\0\xff\n";
    fs::write(&sentinel, sentinel_bytes).unwrap();
    let editor = project.write_executable(
        "editor-intermediate-memory-swap.sh",
        &format!(
            "#!/bin/sh\nmv '{}/memories' '{}' || exit 85\nln -s '{}' '{}/memories' || exit 86\nprintf '\\n# Edited temp copy\\nnever escape through replaced memories ancestor\\n' >> \"$1\" || exit 87\n",
            project.vault.display(),
            displaced.display(),
            outside.display(),
            project.vault.display(),
        ),
    );

    let output = project.rem_with_env(&["edit", &id], "EDITOR", &editor);
    assert!(
        !output.status.success(),
        "editor-time intermediate symlink swap escaped the vault"
    );
    let error = output_text(&output);
    assert!(
        error.contains("parent")
            || error.contains("changed")
            || error.contains("failed to write")
            || error.contains("rollback incomplete"),
        "unexpected editor ancestry error: {error}"
    );
    assert!(
        fs::symlink_metadata(project.vault.join("memories"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read(displaced.join(format!("short/{id}.md"))).unwrap(),
        baseline,
        "editor ancestry swap changed the displaced vault tree"
    );
    assert_eq!(fs::read(&sentinel).unwrap(), sentinel_bytes);
    assert!(
        !outside.join("short").exists(),
        "mutation created an outside short directory"
    );
    let outside_children = fs::read_dir(&outside)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(outside_children, vec![sentinel.file_name().unwrap()]);
    assert_eq!(project.head(), head_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "editor ancestry SQLite cache",
    );
    let journal = project.pending_journal();
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn prepared_memory_mutations_never_absorb_transient_aba_input() {
    const BASELINE_TOKEN: &str = "PREPARED_ABA_BASELINE_INPUT";
    const EXTERNAL_TOKEN: &str = "PREPARED_ABA_EXTERNAL_C_MUST_NOT_LEAK";
    let hooks =
        "before-prepared-mutation-computation,after-prepared-mutation-computation-before-publish";

    for variant in ["edit", "update", "append", "supersede"] {
        let project = Project::new(&format!("prepared-aba-{variant}"));
        project.init();
        let id = added_id(&project.rem_ok(&[
            "add",
            "--short",
            &format!("# Prepared ABA baseline {variant}\n{BASELINE_TOKEN}"),
        ]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let baseline_text = String::from_utf8(baseline.clone()).unwrap();
        let external_text = baseline_text
            .replacen("kind: note", "kind: decision", 1)
            .replace(BASELINE_TOKEN, EXTERNAL_TOKEN);
        assert_ne!(external_text.as_bytes(), baseline);
        assert!(external_text.contains(EXTERNAL_TOKEN));
        let baseline_payload = project.root.join(format!("{variant}-baseline-B.bin"));
        let external_payload = project.root.join(format!("{variant}-external-C.bin"));
        let actor_state = project.root.join(format!("{variant}-aba-injected"));
        let actor_done = project.root.join(format!("{variant}-aba-restored"));
        fs::write(&baseline_payload, &baseline).unwrap();
        fs::write(&external_payload, external_text.as_bytes()).unwrap();
        let actor = project.write_executable(
            &format!("{variant}-aba-actor.sh"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n  before-prepared-mutation-computation)\n    test ! -e '{done}' || exit 70\n    cp '{external}' '{target}' || exit 71\n    cmp -s '{external}' '{target}' || exit 72\n    printf '%s\\n' injected > '{state}' || exit 73\n    ;;\n  after-prepared-mutation-computation-before-publish)\n    if test -f '{state}'; then\n      cmp -s '{external}' '{target}' || exit 74\n      cp '{baseline}' '{target}' || exit 75\n      cmp -s '{baseline}' '{target}' || exit 76\n      mv '{state}' '{done}' || exit 77\n    fi\n    ;;\n  *) exit 78 ;;\nesac\n",
                done = actor_done.display(),
                external = external_payload.display(),
                target = path.display(),
                state = actor_state.display(),
                baseline = baseline_payload.display(),
            ),
        );
        let editor_observed_baseline = project.root.join("editor-observed-prepared-B");
        let editor = project.write_executable(
            &format!("{variant}-prepared-editor.sh"),
            &format!(
                "#!/bin/sh\ngrep -q '{baseline_token}' \"$1\" || exit 79\nif grep -q '{external_token}' \"$1\"; then exit 80; fi\nprintf '\\nEDIT_M_FROM_PREPARED_B\\n' >> \"$1\" || exit 81\nprintf '%s\\n' observed > '{observed}'\n",
                baseline_token = BASELINE_TOKEN,
                external_token = EXTERNAL_TOKEN,
                observed = editor_observed_baseline.display(),
            ),
        );
        let head_before = project.head();
        let output = match variant {
            "edit" => {
                project.rem_with_editor_and_transaction_hook(&["edit", &id], &editor, hooks, &actor)
            }
            "update" => project.rem_with_transaction_hook(
                &[
                    "update",
                    &id,
                    "# Update from Prepared B\nUPDATE_M_FROM_PREPARED_B",
                ],
                hooks,
                &actor,
            ),
            "append" => project.rem_with_transaction_hook(
                &["append", &id, "APPEND_M_FROM_PREPARED_B"],
                hooks,
                &actor,
            ),
            "supersede" => project.rem_with_transaction_hook(
                &[
                    "supersede",
                    &id,
                    "# Supersede from Prepared B\nSUPERSEDE_M_FROM_PREPARED_B",
                ],
                hooks,
                &actor,
            ),
            _ => unreachable!(),
        };
        assert!(
            output.status.success(),
            "{variant} rejected a safe Prepared-B-derived ABA result:\n{}",
            output_text(&output)
        );
        assert!(
            actor_done.is_file() && !actor_state.exists(),
            "{variant} did not execute the complete B->C->B actor sequence"
        );
        if variant == "edit" {
            assert!(
                editor_observed_baseline.is_file(),
                "editor did not receive the immutable Prepared B image"
            );
        }
        assert_ne!(project.head(), head_before, "{variant} did not commit M");
        let history = git_log_all(&project);
        assert!(
            !history.contains(EXTERNAL_TOKEN),
            "{variant} absorbed transient C into Git history"
        );
        assert!(
            !bytes_contain(
                &fs::read(project.index_path()).unwrap(),
                EXTERNAL_TOKEN.as_bytes()
            ),
            "{variant} absorbed transient C into SQLite"
        );
        for args in [
            ["grep", "-n", EXTERNAL_TOKEN].as_slice(),
            ["grep", "--cached", "-n", EXTERNAL_TOKEN].as_slice(),
        ] {
            let grep = project.git(args);
            assert!(
                !grep.status.success() && grep.stdout.is_empty(),
                "{variant} left transient C in the worktree or index: {}",
                String::from_utf8_lossy(&grep.stdout)
            );
        }
        let expected_marker = match variant {
            "edit" => "EDIT_M_FROM_PREPARED_B",
            "update" => "UPDATE_M_FROM_PREPARED_B",
            "append" => "APPEND_M_FROM_PREPARED_B",
            "supersede" => "SUPERSEDE_M_FROM_PREPARED_B",
            _ => unreachable!(),
        };
        assert!(
            history.contains(expected_marker),
            "{variant} did not commit its Prepared-B-derived M"
        );
        if matches!(variant, "edit" | "append") {
            assert!(
                history.contains(BASELINE_TOKEN),
                "{variant} did not preserve its Prepared B input"
            );
        }
        project.assert_no_transaction_residue();
        project.assert_no_recovery_conflicts();
    }
}

#[test]
fn prepared_gitignore_update_never_absorbs_transient_aba_input() {
    const EXTERNAL_TOKEN: &str = "PREPARED_GITIGNORE_EXTERNAL_C_MUST_NOT_LEAK";
    let project = Project::new("prepared-gitignore-aba");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Prepared gitignore ABA baseline\nmutation body remains independent",
    ]));
    let gitignore = project.vault.join(".gitignore");
    let original = fs::read_to_string(&gitignore).unwrap();
    let missing_entry = ".rem/retained-quarantines/\n";
    let baseline = original.replacen(missing_entry, "", 1);
    assert_ne!(
        baseline, original,
        "fixture did not remove a required entry"
    );
    fs::write(&gitignore, &baseline).unwrap();
    let external = format!("{baseline}# {EXTERNAL_TOKEN}\n");
    let baseline_payload = project.root.join("gitignore-baseline-B");
    let external_payload = project.root.join("gitignore-external-C");
    let actor_state = project.root.join("gitignore-aba-injected");
    let actor_done = project.root.join("gitignore-aba-restored");
    fs::write(&baseline_payload, baseline.as_bytes()).unwrap();
    fs::write(&external_payload, external.as_bytes()).unwrap();
    let actor = project.write_executable(
        "gitignore-aba-actor.sh",
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n  before-prepared-mutation-computation)\n    cp '{external}' '{target}' || exit 82\n    cmp -s '{external}' '{target}' || exit 83\n    printf '%s\\n' injected > '{state}' || exit 84\n    ;;\n  after-prepared-mutation-computation-before-publish)\n    if test -f '{state}'; then\n      cmp -s '{external}' '{target}' || exit 85\n      cp '{baseline}' '{target}' || exit 86\n      cmp -s '{baseline}' '{target}' || exit 87\n      mv '{state}' '{done}' || exit 88\n    fi\n    ;;\n  *) exit 89 ;;\nesac\n",
            external = external_payload.display(),
            target = gitignore.display(),
            state = actor_state.display(),
            baseline = baseline_payload.display(),
            done = actor_done.display(),
        ),
    );
    let head_before = project.head();
    let output = project.rem_with_transaction_hook(
        &[
            "update",
            "--accept-external",
            &id,
            "# Prepared gitignore result\nGITIGNORE_ABA_TRANSACTION_M",
        ],
        "before-prepared-mutation-computation,after-prepared-mutation-computation-before-publish",
        &actor,
    );
    assert!(
        output.status.success(),
        "Prepared .gitignore ABA mutation failed:\n{}",
        output_text(&output)
    );
    assert!(
        actor_done.is_file() && !actor_state.exists(),
        "the .gitignore actor did not complete B->C->B"
    );
    let committed_gitignore = fs::read_to_string(&gitignore).unwrap();
    assert!(committed_gitignore.contains(missing_entry.trim()));
    assert!(!committed_gitignore.contains(EXTERNAL_TOKEN));
    assert_ne!(project.head(), head_before);
    let history = git_log_all(&project);
    assert!(history.contains("GITIGNORE_ABA_TRANSACTION_M"));
    assert!(
        !history.contains(EXTERNAL_TOKEN),
        "transient .gitignore C entered Git history"
    );
    assert!(
        !bytes_contain(
            &fs::read(project.index_path()).unwrap(),
            EXTERNAL_TOKEN.as_bytes()
        ),
        "transient .gitignore C entered SQLite"
    );
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn private_expected_tree_keeps_new_m_when_live_status_is_transiently_empty() {
    let project = Project::new("private-expected-status-empty-aba");
    project.init();
    let saved_m = project.root.join("status-empty-saved-M");
    let target_marker = project.root.join("status-empty-target");
    let exclude_backup = project.root.join("status-empty-exclude-B");
    let actor_state = project.root.join("status-empty-observed");
    let actor_done = project.root.join("status-empty-restored");
    let actor = project.write_executable(
        "private-expected-status-empty-actor.sh",
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n  before-private-expected-index-diff)\n    target=$(find '{vault}/memories/short' -type f -name '*.md' -print | head -n 1)\n    test -n \"$target\" || exit 98\n    cp \"$target\" '{saved}' || exit 99\n    printf '%s\\n' \"$target\" > '{target_marker}' || exit 100\n    cp '{vault}/.git/info/exclude' '{exclude_backup}' || exit 101\n    printf '%s\\n' '/memories/short/' >> '{vault}/.git/info/exclude' || exit 102\n    rm \"$target\" || exit 103\n    status=$(GIT_OPTIONAL_LOCKS=0 git -C '{vault}' status --porcelain=v1 --untracked-files=all) || exit 104\n    test -z \"$status\" || exit 105\n    printf '%s\\n' empty > '{state}' || exit 106\n    ;;\n  after-private-expected-index-diff)\n    test -f '{state}' || exit 107\n    target=$(sed -n '1p' '{target_marker}')\n    cp '{saved}' \"$target\" || exit 108\n    cp '{exclude_backup}' '{vault}/.git/info/exclude' || exit 109\n    mv '{state}' '{done}' || exit 110\n    ;;\n  *) exit 111 ;;\nesac\n",
            vault = project.vault.display(),
            saved = saved_m.display(),
            target_marker = target_marker.display(),
            exclude_backup = exclude_backup.display(),
            state = actor_state.display(),
            done = actor_done.display(),
        ),
    );

    let output = project.rem_with_transaction_hook(
        &[
            "add",
            "--short",
            "# Private expected status M\nPRIVATE_EXPECTED_STATUS_M",
        ],
        "before-private-expected-index-diff,after-private-expected-index-diff",
        &actor,
    );
    assert!(
        output.status.success(),
        "live empty status suppressed sealed M:\n{}",
        output_text(&output)
    );
    assert!(
        actor_done.is_file() && !actor_state.exists(),
        "status-empty actor did not restore M"
    );
    let id = added_id(&String::from_utf8_lossy(&output.stdout));
    let relative = format!("memories/short/{id}.md");
    let transaction = fs::read(project.vault.join(&relative)).unwrap();
    assert!(bytes_contain(&transaction, b"PRIVATE_EXPECTED_STATUS_M"));
    assert_eq!(
        git_object(&project, &format!("HEAD:{relative}")),
        transaction
    );
    assert_eq!(git_object(&project, &format!(":{relative}")), transaction);
    assert!(
        sqlite_memory_body(&project, &id)
            .is_some_and(|body| body.contains("PRIVATE_EXPECTED_STATUS_M")),
        "SQLite omitted sealed M after transient empty live status"
    );
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn private_expected_diff_ignores_transient_live_index_m_to_b_aba() {
    let project = Project::new("private-expected-index-aba");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Private expected index baseline\nlive index begins at B",
    ]));
    let relative = format!("memories/short/{id}.md");
    let live_index_backup = project.root.join("private-index-live-B");
    let actor_state = project.root.join("private-index-aba-observed");
    let actor_done = project.root.join("private-index-aba-done");
    let actor = project.write_executable(
        "private-expected-index-aba-actor.sh",
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n  before-private-expected-index-diff)\n    expected=$(find '{vault}/.rem/tx' -type f -name 'git-index.expected' -print | head -n 1)\n    test -n \"$expected\" || exit 112\n    cp '{vault}/.git/index' '{backup}' || exit 113\n    cp \"$expected\" '{vault}/.git/index' || exit 114\n    if GIT_OPTIONAL_LOCKS=0 git -C '{vault}' diff --cached --quiet; then exit 115; fi\n    cp '{backup}' '{vault}/.git/index' || exit 116\n    GIT_OPTIONAL_LOCKS=0 git -C '{vault}' diff --cached --quiet || exit 117\n    cmp -s '{backup}' '{vault}/.git/index' || exit 118\n    printf '%s\\n' observed > '{state}' || exit 119\n    ;;\n  after-private-expected-index-diff)\n    test -f '{state}' || exit 120\n    GIT_OPTIONAL_LOCKS=0 git -C '{vault}' diff --cached --quiet || exit 121\n    mv '{state}' '{done}' || exit 122\n    ;;\n  *) exit 123 ;;\nesac\n",
            vault = project.vault.display(),
            backup = live_index_backup.display(),
            state = actor_state.display(),
            done = actor_done.display(),
        ),
    );

    let output = project.rem_with_transaction_hook(
        &[
            "update",
            &id,
            "# Private expected index M\nPRIVATE_EXPECTED_INDEX_M",
        ],
        "before-private-expected-index-diff,after-private-expected-index-diff",
        &actor,
    );
    assert!(
        output.status.success(),
        "live index M->B ABA suppressed private expected M:\n{}",
        output_text(&output)
    );
    assert!(
        actor_done.is_file() && !actor_state.exists(),
        "live-index ABA actor did not observe the private diff boundary"
    );
    let transaction = fs::read(project.vault.join(&relative)).unwrap();
    assert!(bytes_contain(&transaction, b"PRIVATE_EXPECTED_INDEX_M"));
    assert_eq!(
        git_object(&project, &format!("HEAD:{relative}")),
        transaction
    );
    assert_eq!(git_object(&project, &format!(":{relative}")), transaction);
    assert!(
        sqlite_memory_body(&project, &id)
            .is_some_and(|body| body.contains("PRIVATE_EXPECTED_INDEX_M")),
        "SQLite omitted M after live-index ABA"
    );
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn logical_reindex_scan_never_absorbs_transient_live_c() {
    const BASELINE_TOKEN: &str = "LOGICAL_REINDEX_BASELINE_B";
    const EXTERNAL_TOKEN: &str = "LOGICAL_REINDEX_EXTERNAL_C_MUST_NOT_LEAK";
    const TRANSACTION_TOKEN: &str = "LOGICAL_REINDEX_TRANSACTION_M";
    let project = Project::new("logical-reindex-live-c");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        &format!("# Logical reindex baseline\n{BASELINE_TOKEN}"),
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read_to_string(&path).unwrap();
    let external = baseline.replace(BASELINE_TOKEN, EXTERNAL_TOKEN);
    let external_payload = project.root.join("logical-reindex-external-C");
    let saved_transaction = project.root.join("logical-reindex-saved-M");
    let actor_state = project.root.join("logical-reindex-C-live");
    let actor_done = project.root.join("logical-reindex-M-restored");
    fs::write(&external_payload, external.as_bytes()).unwrap();
    let actor = project.write_executable(
        "logical-reindex-aba-actor.sh",
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n  before-logical-reindex-scan)\n    cp '{target}' '{saved}' || exit 132\n    grep -q '{transaction}' '{saved}' || exit 133\n    cp '{external}' '{target}' || exit 134\n    cmp -s '{external}' '{target}' || exit 135\n    printf '%s\\n' live > '{state}' || exit 136\n    ;;\n  after-logical-reindex-scan-before-publish)\n    test -f '{state}' || exit 137\n    cmp -s '{external}' '{target}' || exit 138\n    cp '{saved}' '{target}' || exit 139\n    cmp -s '{saved}' '{target}' || exit 140\n    mv '{state}' '{done}' || exit 141\n    ;;\n  *) exit 142 ;;\nesac\n",
            target = path.display(),
            saved = saved_transaction.display(),
            transaction = TRANSACTION_TOKEN,
            external = external_payload.display(),
            state = actor_state.display(),
            done = actor_done.display(),
        ),
    );

    let output = project.rem_with_transaction_hook(
        &[
            "update",
            &id,
            &format!("# Logical reindex transaction\n{TRANSACTION_TOKEN}"),
        ],
        "before-logical-reindex-scan,after-logical-reindex-scan-before-publish",
        &actor,
    );
    assert!(
        output.status.success(),
        "logical reindex trusted live C instead of sealed M:\n{}",
        output_text(&output)
    );
    assert!(
        actor_done.is_file() && !actor_state.exists(),
        "logical reindex actor did not keep C live for the complete scan"
    );
    let transaction = fs::read(&path).unwrap();
    assert!(bytes_contain(&transaction, TRANSACTION_TOKEN.as_bytes()));
    assert!(!bytes_contain(&transaction, EXTERNAL_TOKEN.as_bytes()));
    assert_eq!(
        git_object(&project, &format!("HEAD:{relative}")),
        transaction
    );
    assert_eq!(git_object(&project, &format!(":{relative}")), transaction);
    let sqlite_body = sqlite_memory_body(&project, &id).expect("SQLite omitted M");
    assert!(sqlite_body.contains(TRANSACTION_TOKEN));
    assert!(!sqlite_body.contains(EXTERNAL_TOKEN));
    assert!(!git_log_all(&project).contains(EXTERNAL_TOKEN));
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn add_revalidates_source_identity_against_the_resolved_prepared_baseline() {
    let project = Project::new("prepared-add-source-identity");
    project.init();
    let relative = "memories/short/external-prepared-source.md";
    let path = project.vault.join(relative);
    let external = b"---\nid: external-prepared-source\ntype: short\nscope: user\nkind: note\nstatus: active\ncreated_at: 1\nupdated_at: 1\ntags: []\ntitle: null\nsource: imported\nsource_id: shared-prepared-event\nagent: null\nsession: null\nconfidence: 1.0\npromoted_from: null\nsupersedes: []\n---\n# External Prepared Source\nthis source identity exists only after external resolution\n";
    fs::write(&path, external).unwrap();
    let head_before = project.head();
    let raw_git_index_before = fs::read(project.vault.join(".git/index")).unwrap();
    let cache_before = fs::read(project.index_path()).unwrap();

    let output = project.rem(&[
        "add",
        "--short",
        "--accept-external",
        "--source",
        "imported",
        "--source-id",
        "shared-prepared-event",
        "# Duplicate Prepared Source\nthis transaction must not be created",
    ]);
    assert!(
        !output.status.success(),
        "add bypassed a source identity introduced by Prepared external resolution"
    );
    let error = output_text(&output);
    assert!(
        error.contains("source identity")
            && error.contains("already belongs to memory external-prepared-source")
            && error.contains("imported")
            && error.contains("shared-prepared-event"),
        "unexpected Prepared source-identity rejection: {error}"
    );
    assert_eq!(fs::read(&path).unwrap(), external);
    assert_eq!(project.head(), head_before);
    assert_file_bytes(
        &project.vault.join(".git/index"),
        &raw_git_index_before,
        "Prepared source-identity Git index",
    );
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "Prepared source-identity SQLite cache",
    );
    assert!(
        !git_log_all(&project).contains("this transaction must not be created"),
        "rejected duplicate source entered Git history"
    );
    assert!(
        project
            .git_ok(&["status", "--short", "--untracked-files=all"])
            .contains(relative),
        "external Prepared source was not preserved"
    );
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn conflict_batch_creation_uses_prepared_conflicts_across_transient_aba_input() {
    const BASELINE_TOKEN: &str = "PREPARED_CONFLICT_BATCH_DUPLICATE_B";
    const EXTERNAL_TOKEN: &str = "PREPARED_CONFLICT_BATCH_EXTERNAL_C_MUST_NOT_LEAK";
    let project = Project::new("prepared-conflict-batch-aba");
    project.init();
    let first = added_id(&project.rem_ok(&[
        "add",
        "--short",
        &format!("# Prepared batch duplicate\n{BASELINE_TOKEN}"),
    ]));
    let second = added_id(&project.rem_ok(&[
        "add",
        "--short",
        &format!("# Prepared batch duplicate\n{BASELINE_TOKEN}"),
    ]));
    assert_ne!(first, second);
    let relative = format!("memories/short/{second}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let external = String::from_utf8(baseline.clone())
        .unwrap()
        .replace(BASELINE_TOKEN, EXTERNAL_TOKEN);
    let baseline_payload = project.root.join("batch-conflict-baseline-B");
    let external_payload = project.root.join("batch-conflict-external-C");
    let actor_state = project.root.join("batch-conflict-aba-injected");
    let actor_done = project.root.join("batch-conflict-aba-restored");
    fs::write(&baseline_payload, &baseline).unwrap();
    fs::write(&external_payload, external.as_bytes()).unwrap();
    let actor = project.write_executable(
        "batch-conflict-aba-actor.sh",
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n  before-prepared-mutation-computation)\n    cp '{external}' '{target}' || exit 90\n    cmp -s '{external}' '{target}' || exit 91\n    printf '%s\\n' injected > '{state}' || exit 92\n    ;;\n  after-prepared-mutation-computation-before-publish)\n    if test -f '{state}'; then\n      cmp -s '{external}' '{target}' || exit 93\n      cp '{baseline}' '{target}' || exit 94\n      cmp -s '{baseline}' '{target}' || exit 95\n      mv '{state}' '{done}' || exit 96\n    fi\n    ;;\n  *) exit 97 ;;\nesac\n",
            external = external_payload.display(),
            target = path.display(),
            state = actor_state.display(),
            baseline = baseline_payload.display(),
            done = actor_done.display(),
        ),
    );
    let output = project.rem_with_transaction_hook(
        &["conflict", "batch", "create", "--all-open"],
        "before-prepared-mutation-computation,after-prepared-mutation-computation-before-publish",
        &actor,
    );
    assert!(
        output.status.success(),
        "conflict batch creation trusted transient live C instead of Prepared B:\n{}",
        output_text(&output)
    );
    assert!(
        actor_done.is_file() && !actor_state.exists(),
        "conflict batch actor did not complete B->C->B"
    );
    let batch_id = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .find(|field| field.starts_with("batch-"))
        .expect("batch creation omitted its batch id")
        .to_owned();
    let batch_root = project.vault.join("conflicts/batches").join(&batch_id);
    let batch_files = snapshot_regular_files(&batch_root);
    assert!(
        batch_files
            .iter()
            .any(|(_, bytes)| bytes_contain(bytes, first.as_bytes())),
        "Prepared conflict member {first} was omitted from the batch"
    );
    assert!(
        batch_files
            .iter()
            .any(|(_, bytes)| bytes_contain(bytes, second.as_bytes())),
        "Prepared conflict member {second} was omitted from the batch"
    );
    assert_eq!(fs::read(&path).unwrap(), baseline);
    assert!(!git_log_all(&project).contains(EXTERNAL_TOKEN));
    assert!(
        !bytes_contain(
            &fs::read(project.index_path()).unwrap(),
            EXTERNAL_TOKEN.as_bytes()
        ),
        "transient conflict source C entered SQLite"
    );
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn conflict_batch_apply_uses_prepared_sources_and_history_across_transient_aba_input() {
    const BASELINE_TOKEN: &str = "PREPARED_BATCH_APPLY_SOURCE_B";
    const EXTERNAL_TOKEN: &str = "PREPARED_BATCH_APPLY_EXTERNAL_C_MUST_NOT_LEAK";
    let project = Project::new("prepared-conflict-batch-apply-aba");
    project.init();
    project.enroll_approval();
    let kept = added_id(&project.rem_ok(&[
        "add",
        "--short",
        &format!("# Prepared batch apply duplicate\n{BASELINE_TOKEN}"),
    ]));
    let loser = added_id(&project.rem_ok(&[
        "add",
        "--short",
        &format!("# Prepared batch apply duplicate\n{BASELINE_TOKEN}"),
    ]));
    let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
    let batch_id = created
        .split_whitespace()
        .find(|field| field.starts_with("batch-"))
        .expect("batch creation omitted its id")
        .to_owned();
    let reviewed = project.review_conflict_batch(&batch_id, &format!("keep {kept}"));
    assert!(
        reviewed.status.success(),
        "batch review failed:\n{}",
        output_text(&reviewed)
    );
    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    let digest = status
        .lines()
        .find_map(|line| line.strip_prefix("review_digest: "))
        .expect("ready batch status omitted review_digest")
        .to_owned();
    assert!(status.contains("ready: true"), "{status}");

    let relative = format!("memories/short/{loser}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let external = String::from_utf8(baseline.clone())
        .unwrap()
        .replace(BASELINE_TOKEN, EXTERNAL_TOKEN);
    let baseline_payload = project.root.join("batch-apply-source-B");
    let external_payload = project.root.join("batch-apply-source-C");
    let actor_state = project.root.join("batch-apply-aba-injected");
    let actor_done = project.root.join("batch-apply-aba-restored");
    fs::write(&baseline_payload, &baseline).unwrap();
    fs::write(&external_payload, external.as_bytes()).unwrap();
    let actor = project.write_executable(
        "batch-apply-aba-actor.sh",
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n  before-prepared-mutation-computation)\n    cp '{external}' '{target}' || exit 124\n    cmp -s '{external}' '{target}' || exit 125\n    printf '%s\\n' injected > '{state}' || exit 126\n    ;;\n  after-prepared-mutation-computation-before-publish)\n    if test -f '{state}'; then\n      cmp -s '{external}' '{target}' || exit 127\n      cp '{baseline}' '{target}' || exit 128\n      cmp -s '{baseline}' '{target}' || exit 129\n      mv '{state}' '{done}' || exit 130\n    fi\n    ;;\n  *) exit 131 ;;\nesac\n",
            external = external_payload.display(),
            target = path.display(),
            state = actor_state.display(),
            baseline = baseline_payload.display(),
            done = actor_done.display(),
        ),
    );
    let mut apply_args = vec![
        "conflict",
        "batch",
        "apply",
        &batch_id,
        "--approve",
        &digest,
        "--approver",
        "prepared-aba-approver",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    apply_args.extend(TestApprovalSigner::ensure_in(&project.root).signing_args());
    let borrowed_apply_args = apply_args.iter().map(String::as_str).collect::<Vec<_>>();
    let applied = project.rem_with_transaction_hook(
        &borrowed_apply_args,
        "before-prepared-mutation-computation,after-prepared-mutation-computation-before-publish",
        &actor,
    );
    assert!(
        applied.status.success(),
        "batch apply trusted transient C instead of Prepared B:\n{}",
        output_text(&applied)
    );
    assert!(
        actor_done.is_file() && !actor_state.exists(),
        "batch apply actor did not complete B->C->B"
    );
    assert!(
        String::from_utf8_lossy(&applied.stdout).contains(&format!("applied {batch_id}")),
        "unexpected apply output: {}",
        String::from_utf8_lossy(&applied.stdout)
    );
    let conflict_files = snapshot_regular_files(&project.vault.join("conflicts"));
    assert!(
        conflict_files
            .iter()
            .all(|(_, bytes)| !bytes_contain(bytes, EXTERNAL_TOKEN.as_bytes())),
        "transient C entered batch items, body refs, ledger, or history"
    );
    assert!(
        !git_log_all(&project).contains(EXTERNAL_TOKEN),
        "transient batch source C entered Git history"
    );
    assert!(
        !bytes_contain(
            &fs::read(project.index_path()).unwrap(),
            EXTERNAL_TOKEN.as_bytes()
        ),
        "transient batch source C entered SQLite"
    );
    let kept_memory = project.rem_ok(&["show", &kept]);
    assert!(kept_memory.contains(BASELINE_TOKEN));
    assert!(!kept_memory.contains(EXTERNAL_TOKEN));
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn preopened_same_inode_writer_after_quarantine_validation_is_retained_exactly() {
    let project = Project::new("preopened-same-inode-forward-write");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Preopened writer baseline\nexternal fd opens this inode before update",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let baseline_metadata = fs::metadata(&path).unwrap();
    let phase_one = vec![b'C'; baseline.len()];
    let phase_two = vec![b'D'; baseline.len()];
    let mut writer = PreopenedWriter::spawn(
        &project,
        "preopened-forward-writer",
        &path,
        &phase_one,
        &phase_two,
    );
    let callback = writer.release_callback(
        &project,
        "release-preopened-writer.sh",
        "after-quarantine-validation-before-retention",
    );
    let head_before = project.head();

    let output = project.rem_with_transaction_hook(
        &[
            "update",
            &id,
            "# Transaction M\nretain bytes written through an already-open fd",
        ],
        "after-quarantine-validation-before-retention",
        &callback,
    );
    assert!(
        output.status.success(),
        "held-FD update failed:\n{}",
        output_text(&output)
    );
    let transaction = fs::read(&path).unwrap();
    assert!(bytes_contain(
        &transaction,
        b"retain bytes written through an already-open fd"
    ));
    assert_ne!(
        project.head(),
        head_before,
        "update did not publish a commit"
    );
    assert_eq!(
        git_object(&project, &format!("HEAD:{relative}")),
        transaction
    );
    assert_eq!(git_object(&project, &format!(":{relative}")), transaction);
    assert!(
        sqlite_memory_body(&project, &id)
            .is_some_and(|body| body.contains("retain bytes written through an already-open fd")),
        "SQLite cache did not publish transaction M"
    );
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();

    let retained =
        retained_entry_for_inode(&project, baseline_metadata.dev(), baseline_metadata.ino());
    assert_eq!(fs::read(&retained).unwrap(), phase_one);
    assert_retained_manifest(
        &retained,
        &relative,
        &baseline,
        baseline_metadata.dev(),
        baseline_metadata.ino(),
    );
    assert_retained_root_excluded(&project);

    writer.finish_second_write();
    assert_eq!(fs::read(&retained).unwrap(), phase_two);
    let retained_metadata = fs::metadata(&retained).unwrap();
    assert!(
        retained_metadata.dev() == baseline_metadata.dev()
            && retained_metadata.ino() == baseline_metadata.ino(),
        "retention changed the preopened inode identity"
    );
    let doctor = project.rem(&["doctor"]);
    assert!(
        doctor.status.success(),
        "doctor rejected mutable retained evidence:\n{}",
        output_text(&doctor)
    );
    let doctor = output_text(&doctor);
    assert!(
        doctor.contains("permanently retained quarantine evidence changed after retention")
            && doctor.contains("no automatic purge")
            && doctor.contains(project.retained_root().to_string_lossy().as_ref()),
        "doctor did not classify mutable retained evidence safely: {doctor}"
    );
    assert_eq!(fs::read(&retained).unwrap(), phase_two);
    let idle_recovery = project.rem(&["recover"]);
    assert!(
        idle_recovery.status.success(),
        "idle recovery rejected retained evidence:\n{}",
        output_text(&idle_recovery)
    );
    assert_eq!(fs::read(&retained).unwrap(), phase_two);
    let follow_up = project.rem_ok(&[
        "add",
        "--short",
        "# Retention exclusion follow-up\nretained inode is not transaction input",
    ]);
    let follow_up = added_id(&follow_up);
    assert!(
        sqlite_memory_body(&project, &follow_up)
            .is_some_and(|body| body.contains("retained inode is not transaction input")),
        "follow-up transaction did not reach SQLite"
    );
    assert_eq!(
        fs::read(&retained).unwrap(),
        phase_two,
        "a later transaction modified retained evidence"
    );
    assert_retained_root_excluded(&project);
}

#[test]
fn preopened_writer_after_delete_capture_is_retained_while_canonical_path_stays_absent() {
    let project = Project::new("preopened-same-inode-delete");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Preopened delete baseline\nretain the removed inode for an active writer",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let baseline_metadata = fs::metadata(&path).unwrap();
    let phase_one = vec![b'C'; baseline.len()];
    let phase_two = vec![b'D'; baseline.len()];
    let mut writer = PreopenedWriter::spawn(
        &project,
        "preopened-delete-writer",
        &path,
        &phase_one,
        &phase_two,
    );
    let callback = writer.release_callback(
        &project,
        "release-preopened-delete-writer.sh",
        "after-quarantine-validation-before-retention",
    );
    let head_before = project.head();

    let output = project.rem_with_transaction_hook(
        &["delete", "--hard", &id, "--approve-hard-delete", &id],
        "after-quarantine-validation-before-retention",
        &callback,
    );
    assert!(
        output.status.success(),
        "held-FD delete failed:\n{}",
        output_text(&output)
    );
    assert!(!path.exists(), "hard delete left a canonical memory");
    assert_ne!(project.head(), head_before);
    assert_git_path_absent(&project, &relative);
    assert!(
        sqlite_memory_body(&project, &id).is_none(),
        "SQLite cache retained the deleted memory"
    );
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();

    let retained =
        retained_entry_for_inode(&project, baseline_metadata.dev(), baseline_metadata.ino());
    assert_eq!(fs::read(&retained).unwrap(), phase_one);
    assert_retained_manifest(
        &retained,
        &relative,
        &baseline,
        baseline_metadata.dev(),
        baseline_metadata.ino(),
    );
    writer.finish_second_write();
    assert_eq!(fs::read(&retained).unwrap(), phase_two);
    assert!(
        !path.exists(),
        "later held-FD write recreated canonical path"
    );
    assert_git_path_absent(&project, &relative);
    assert_retained_root_excluded(&project);
}

#[test]
fn preopened_writer_after_recovery_capture_is_retained_while_every_plane_returns_to_baseline() {
    let project = Project::new("preopened-same-inode-recovery");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Recovery held writer baseline\nrollback must retain the replaced transaction inode",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let head_before = project.head();
    let raw_git_index_before = fs::read(project.vault.join(".git/index")).unwrap();
    let cache_before = fs::read(project.index_path()).unwrap();

    let crashed = project.rem_at_failpoint(
        "after-mutation",
        &[
            "update",
            &id,
            "# Recovery transaction M\nthis inode is open when recovery begins",
        ],
    );
    assert_eq!(crashed.status.code(), Some(86), "failpoint did not crash");
    project.permit_recovery_after_observed_child_exit();
    let transaction = fs::read(&path).unwrap();
    assert!(bytes_contain(
        &transaction,
        b"this inode is open when recovery begins"
    ));
    let transaction_metadata = fs::metadata(&path).unwrap();
    let phase_one = vec![b'C'; transaction.len()];
    let phase_two = vec![b'D'; transaction.len()];
    let mut writer = PreopenedWriter::spawn(
        &project,
        "preopened-recovery-writer",
        &path,
        &phase_one,
        &phase_two,
    );
    let callback = writer.release_callback(
        &project,
        "release-preopened-recovery-writer.sh",
        "after-recovery-quarantine-validation-before-retention",
    );

    let recovery = project.rem_with_transaction_hook(
        &["recover"],
        "after-recovery-quarantine-validation-before-retention",
        &callback,
    );
    assert_recovery_conflict_failure(&recovery, &relative);
    assert_eq!(fs::read(&path).unwrap(), baseline);
    assert_eq!(project.head(), head_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert_file_bytes(
        &project.vault.join(".git/index"),
        &raw_git_index_before,
        "held-FD recovery raw Git index",
    );
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "held-FD recovery SQLite cache",
    );
    let journal = project.pending_journal();
    let artifact = project.artifact_for(&journal, &relative);
    assert_conflict_artifact(
        &artifact,
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &phase_one,
            executable: false,
        },
    );
    assert_lock_released_but_journal_retained(&project, &journal);

    let retained = retained_entry_for_inode(
        &project,
        transaction_metadata.dev(),
        transaction_metadata.ino(),
    );
    assert_eq!(fs::read(&retained).unwrap(), phase_one);
    assert_retained_manifest(
        &retained,
        &relative,
        &transaction,
        transaction_metadata.dev(),
        transaction_metadata.ino(),
    );
    writer.finish_second_write();
    assert_eq!(fs::read(&retained).unwrap(), phase_two);
    assert_eq!(
        fs::read(artifact.join("external")).unwrap(),
        phase_one,
        "later writes through the retained inode changed the recorded C payload"
    );
    let artifact_before_second_recovery = snapshot_regular_files(&artifact);
    let retained_metadata_before_second_recovery = fs::metadata(&retained).unwrap();

    let repeated_recovery = project.rem(&["recover"]);
    assert_recovery_conflict_failure(&repeated_recovery, &relative);
    assert_eq!(project.pending_journals(), vec![journal.clone()]);
    assert_eq!(
        snapshot_regular_files(&artifact),
        artifact_before_second_recovery,
        "a repeated recovery changed the durable B/M/C artifact"
    );
    assert_eq!(fs::read(&retained).unwrap(), phase_two);
    let retained_metadata_after_second_recovery = fs::metadata(&retained).unwrap();
    assert_eq!(
        (
            retained_metadata_after_second_recovery.dev(),
            retained_metadata_after_second_recovery.ino()
        ),
        (
            retained_metadata_before_second_recovery.dev(),
            retained_metadata_before_second_recovery.ino()
        ),
        "a repeated recovery replaced the permanently retained inode"
    );
    assert_eq!(fs::read(&path).unwrap(), baseline);
    assert_eq!(project.head(), head_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert_file_bytes(
        &project.vault.join(".git/index"),
        &raw_git_index_before,
        "repeated held-FD recovery raw Git index",
    );
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "post-writer recovery SQLite cache",
    );
    assert_lock_released_but_journal_retained(&project, &journal);
    assert_retained_root_excluded(&project);
}

#[test]
fn crash_after_provenance_artifact_keeps_immutable_c_across_recovery_retries() {
    let project = Project::new("crash-after-provenance-artifact");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Provenance crash baseline\nrecovery must retain immutable conflict evidence",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let head_before = project.head();
    let raw_git_index_before = fs::read(project.vault.join(".git/index")).unwrap();
    let cache_before = fs::read(project.index_path()).unwrap();

    let mutation_crash = project.rem_at_failpoint(
        "after-mutation",
        &[
            "update",
            &id,
            "# Provenance crash transaction\nM must remain available after every retry",
        ],
    );
    assert_eq!(
        mutation_crash.status.code(),
        Some(86),
        "mutation setup did not crash: {}",
        output_text(&mutation_crash)
    );
    project.permit_recovery_after_observed_child_exit();
    let transaction = fs::read(&path).unwrap();
    let transaction_metadata = fs::metadata(&path).unwrap();
    let phase_one = vec![b'C'; transaction.len()];
    let phase_two = vec![b'D'; transaction.len()];
    let mut writer = PreopenedWriter::spawn(
        &project,
        "provenance-artifact-writer",
        &path,
        &phase_one,
        &phase_two,
    );
    let callback = writer.release_callback(
        &project,
        "release-provenance-artifact-writer.sh",
        "after-recovery-quarantine-validation-before-retention",
    );

    let artifact_crash = project.rem_with_transaction_hook_at_failpoint(
        &["recover"],
        "after-recovery-quarantine-validation-before-retention",
        &callback,
        "after-recovery-provenance-artifact-before-intent-clear",
    );
    assert_eq!(
        artifact_crash.status.code(),
        Some(86),
        "recovery did not crash after durable provenance artifact: {}",
        output_text(&artifact_crash)
    );
    assert_eq!(fs::read(&path).unwrap(), baseline);
    let journal = project.pending_journal();
    let artifact = project.artifact_for(&journal, &relative);
    assert_conflict_artifact(
        &artifact,
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &phase_one,
            executable: false,
        },
    );
    let artifact_before_retries = snapshot_regular_files(&artifact);
    let retained = retained_entry_for_inode(
        &project,
        transaction_metadata.dev(),
        transaction_metadata.ino(),
    );
    assert_eq!(fs::read(&retained).unwrap(), phase_one);
    writer.finish_second_write();
    assert_eq!(fs::read(&retained).unwrap(), phase_two);
    let retained_metadata = fs::metadata(&retained).unwrap();

    for attempt in 1..=2 {
        let recovered = project.rem(&["recover"]);
        assert_recovery_conflict_failure(&recovered, &relative);
        assert_eq!(
            project.pending_journals(),
            vec![journal.clone()],
            "recovery attempt {attempt} changed the pending journal"
        );
        assert_eq!(
            snapshot_regular_files(&artifact),
            artifact_before_retries,
            "recovery attempt {attempt} changed immutable B/M/C evidence"
        );
        assert_eq!(fs::read(&retained).unwrap(), phase_two);
        let current_retained_metadata = fs::metadata(&retained).unwrap();
        assert_eq!(
            (
                current_retained_metadata.dev(),
                current_retained_metadata.ino()
            ),
            (retained_metadata.dev(), retained_metadata.ino()),
            "recovery attempt {attempt} replaced the retained inode"
        );
        assert_eq!(fs::read(&path).unwrap(), baseline);
        assert_eq!(project.head(), head_before);
        assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
        assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
        assert_file_bytes(
            &project.vault.join(".git/index"),
            &raw_git_index_before,
            &format!("recovery attempt {attempt} raw Git index"),
        );
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            &format!("recovery attempt {attempt} SQLite cache"),
        );
        assert_lock_released_but_journal_retained(&project, &journal);
    }
    assert_retained_root_excluded(&project);
}

#[test]
fn preopened_writer_after_external_restore_capture_is_retained_while_head_bytes_return() {
    let project = Project::new("preopened-same-inode-external-restore");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# External restore baseline\ntracked A must return without unlinking active C",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let external = vec![b'X'; baseline.len()];
    fs::write(&path, &external).unwrap();
    let external_metadata = fs::metadata(&path).unwrap();
    let phase_one = vec![b'C'; external.len()];
    let phase_two = vec![b'D'; external.len()];
    let mut writer = PreopenedWriter::spawn(
        &project,
        "preopened-external-restore-writer",
        &path,
        &phase_one,
        &phase_two,
    );
    let callback = writer.release_callback(
        &project,
        "release-preopened-external-restore-writer.sh",
        "after-quarantine-validation-before-retention",
    );
    let approval = format!("add:{}", project.vault.display());

    let output = project.rem_with_transaction_hook(
        &[
            "add",
            "--short",
            "--restore-external",
            "--approve-restore-external",
            &approval,
            "# External restore follow-up\nrestore A and add this separate memory",
        ],
        "after-quarantine-validation-before-retention",
        &callback,
    );
    assert!(
        output.status.success(),
        "held-FD external restore failed:\n{}",
        output_text(&output)
    );
    let added = added_id(&String::from_utf8(output.stdout).unwrap());
    assert_eq!(fs::read(&path).unwrap(), baseline);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert!(
        sqlite_memory_body(&project, &id)
            .is_some_and(|body| body.contains("tracked A must return"))
    );
    assert!(
        sqlite_memory_body(&project, &added)
            .is_some_and(|body| body.contains("restore A and add this separate memory"))
    );
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();

    let retained =
        retained_entry_for_inode(&project, external_metadata.dev(), external_metadata.ino());
    assert_eq!(fs::read(&retained).unwrap(), phase_one);
    assert_retained_manifest(
        &retained,
        &relative,
        &external,
        external_metadata.dev(),
        external_metadata.ino(),
    );
    writer.finish_second_write();
    assert_eq!(fs::read(&retained).unwrap(), phase_two);
    assert_eq!(fs::read(&path).unwrap(), baseline);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_retained_root_excluded(&project);
}

#[test]
fn retention_crash_boundaries_recover_without_orphaning_or_deleting_the_source_inode() {
    for failpoint in [
        "after-namespace-quarantine-rename",
        "after-retained-manifest-durable-before-entry-rename",
        "after-quarantine-retention-rename",
        "after-retained-binding-durable-before-intent-clear",
    ] {
        let project = Project::new(&format!("retention-crash-{failpoint}"));
        project.init();
        let id = added_id(&project.rem_ok(&[
            "add",
            "--short",
            "# Retention crash baseline\nthe source inode must remain durably reachable",
        ]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let baseline_metadata = fs::metadata(&path).unwrap();
        let head_before = project.head();
        let raw_git_index_before = fs::read(project.vault.join(".git/index")).unwrap();
        let cache_before = fs::read(project.index_path()).unwrap();

        let crashed = project.rem_at_failpoint(
            failpoint,
            &[
                "update",
                &id,
                "# Retention crash M\nrecover every retention durability boundary",
            ],
        );
        assert_eq!(
            crashed.status.code(),
            Some(86),
            "{failpoint} did not crash:\n{}",
            output_text(&crashed)
        );
        project.permit_recovery_after_observed_child_exit();
        assert_eq!(project.head(), head_before);
        assert_file_bytes(
            &project.vault.join(".git/index"),
            &raw_git_index_before,
            &format!("{failpoint} pre-recovery raw Git index"),
        );
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            &format!("{failpoint} pre-recovery SQLite cache"),
        );

        let recovery = project.rem(&["recover"]);
        assert!(
            recovery.status.success(),
            "{failpoint} recovery failed:\n{}",
            output_text(&recovery)
        );
        assert_eq!(fs::read(&path).unwrap(), baseline, "{failpoint}");
        assert_eq!(project.head(), head_before, "{failpoint}");
        assert_eq!(
            git_object(&project, &format!("HEAD:{relative}")),
            baseline,
            "{failpoint}"
        );
        assert_eq!(
            git_object(&project, &format!(":{relative}")),
            baseline,
            "{failpoint}"
        );
        assert_file_bytes(
            &project.vault.join(".git/index"),
            &raw_git_index_before,
            &format!("{failpoint} recovered raw Git index"),
        );
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            &format!("{failpoint} recovered SQLite cache"),
        );
        project.assert_no_transaction_residue();
        project.assert_no_recovery_conflicts();
        assert_complete_retained_operations(&project);
        let original_is_canonical = fs::metadata(&path)
            .map(|metadata| {
                metadata.dev() == baseline_metadata.dev()
                    && metadata.ino() == baseline_metadata.ino()
            })
            .unwrap_or(false);
        let original_is_retained = retained_entries(&project.retained_root())
            .iter()
            .any(|entry| {
                fs::metadata(entry)
                    .map(|metadata| {
                        metadata.dev() == baseline_metadata.dev()
                            && metadata.ino() == baseline_metadata.ino()
                    })
                    .unwrap_or(false)
            });
        assert!(
            original_is_canonical ^ original_is_retained,
            "{failpoint} did not leave exactly one durable name for the source inode"
        );
        assert_retained_root_excluded(&project);
    }
}

#[test]
fn recovery_uses_publication_provenance_when_the_canonical_name_is_absent_or_byte_equal() {
    {
        let project = Project::new("prepublication-absent-safe-restore");
        project.init();
        let id = added_id(&project.rem_ok(&[
            "add",
            "--short",
            "# Prepublication baseline\nabsence before publication is safe to restore",
        ]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let baseline_metadata = fs::metadata(&path).unwrap();
        let head_before = project.head();
        let raw_git_index_before = fs::read(project.vault.join(".git/index")).unwrap();
        let cache_before = fs::read(project.index_path()).unwrap();
        let crashed = project.rem_at_failpoint(
            "after-namespace-quarantine-rename",
            &[
                "update",
                &id,
                "# Prepublication M\nstaged desired has not reached canonical namespace",
            ],
        );
        assert_eq!(crashed.status.code(), Some(86));
        project.permit_recovery_after_observed_child_exit();
        assert!(
            !path.exists(),
            "prepublication crash unexpectedly published M"
        );

        let recovery = project.rem(&["recover"]);
        assert!(
            recovery.status.success(),
            "safe prepublication recovery failed:\n{}",
            output_text(&recovery)
        );
        assert_eq!(fs::read(&path).unwrap(), baseline);
        let restored_metadata = fs::metadata(&path).unwrap();
        assert_eq!(
            (restored_metadata.dev(), restored_metadata.ino()),
            (baseline_metadata.dev(), baseline_metadata.ino()),
            "safe prepublication recovery did not restore the quarantined inode"
        );
        assert_eq!(project.head(), head_before);
        assert_file_bytes(
            &project.vault.join(".git/index"),
            &raw_git_index_before,
            "safe prepublication raw Git index",
        );
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            "safe prepublication SQLite cache",
        );
        project.assert_no_transaction_residue();
        project.assert_no_recovery_conflicts();
    }

    {
        let project = Project::new("postpublication-canonical-deleted");
        project.init();
        let id = added_id(&project.rem_ok(&[
            "add",
            "--short",
            "# Postpublication baseline\nexternal absence must remain absent",
        ]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let baseline_metadata = fs::metadata(&path).unwrap();
        let head_before = project.head();
        let raw_git_index_before = fs::read(project.vault.join(".git/index")).unwrap();
        let cache_before = fs::read(project.index_path()).unwrap();
        let crashed = project.rem_at_failpoint(
            "after-retained-manifest-durable-before-entry-rename",
            &[
                "update",
                &id,
                "# Postpublication M\ncanonical M is externally deleted after publication",
            ],
        );
        assert_eq!(crashed.status.code(), Some(86));
        project.permit_recovery_after_observed_child_exit();
        let transaction = fs::read(&path).unwrap();
        assert!(bytes_contain(
            &transaction,
            b"canonical M is externally deleted after publication"
        ));
        fs::remove_file(&path).unwrap();
        let journal = project.pending_journal();

        let recovery = project.rem(&["recover"]);
        assert_recovery_conflict_failure(&recovery, &relative);
        assert!(
            !path.exists(),
            "recovery recreated B over external postpublication absence"
        );
        assert_eq!(project.head(), head_before);
        assert_file_bytes(
            &project.vault.join(".git/index"),
            &raw_git_index_before,
            "postpublication absence raw Git index",
        );
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            "postpublication absence SQLite cache",
        );
        let retained =
            retained_entry_for_inode(&project, baseline_metadata.dev(), baseline_metadata.ino());
        assert_eq!(fs::read(&retained).unwrap(), baseline);
        assert_retained_manifest(
            &retained,
            &relative,
            &baseline,
            baseline_metadata.dev(),
            baseline_metadata.ino(),
        );
        assert_conflict_artifact(
            &project.artifact_for(&journal, &relative),
            &relative,
            ExpectedState::Regular {
                bytes: &baseline,
                executable: false,
            },
            ExpectedState::Regular {
                bytes: &transaction,
                executable: false,
            },
            ExpectedState::Absent,
        );
        assert_lock_released_but_journal_retained(&project, &journal);
        assert_retained_root_excluded(&project);
    }

    {
        let project = Project::new("prepublication-byte-equal-external");
        project.init();
        let id = added_id(&project.rem_ok(&[
            "add",
            "--short",
            "# Byte-equal provenance baseline\nexternal equality is not publication proof",
        ]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let baseline_metadata = fs::metadata(&path).unwrap();
        let head_before = project.head();
        let raw_git_index_before = fs::read(project.vault.join(".git/index")).unwrap();
        let cache_before = fs::read(project.index_path()).unwrap();
        let crashed = project.rem_at_failpoint(
            "after-namespace-quarantine-rename",
            &[
                "update",
                &id,
                "# Byte-equal staged M\nexternal process independently creates these exact bytes",
            ],
        );
        assert_eq!(crashed.status.code(), Some(86));
        project.permit_recovery_after_observed_child_exit();
        assert!(!path.exists());
        let journal = project.pending_journal();
        let namespace = journal.join("namespace");
        let transaction = find_regular_file_containing(
            &namespace,
            b"external process independently creates these exact bytes",
        )
        .map(|path| fs::read(path).unwrap())
        .expect("prepublication crash omitted staged transaction M");
        fs::write(&path, &transaction).unwrap();
        let external_metadata = fs::metadata(&path).unwrap();
        assert_ne!(
            (external_metadata.dev(), external_metadata.ino()),
            (baseline_metadata.dev(), baseline_metadata.ino())
        );

        let recovery = project.rem(&["recover"]);
        assert_recovery_conflict_failure(&recovery, &relative);
        assert_eq!(
            fs::read(&path).unwrap(),
            transaction,
            "byte-equal external C was overwritten"
        );
        let current_metadata = fs::metadata(&path).unwrap();
        assert_eq!(
            (current_metadata.dev(), current_metadata.ino()),
            (external_metadata.dev(), external_metadata.ino()),
            "byte-equal external C was replaced by staged M"
        );
        assert_eq!(project.head(), head_before);
        assert_file_bytes(
            &project.vault.join(".git/index"),
            &raw_git_index_before,
            "byte-equal provenance raw Git index",
        );
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            "byte-equal provenance SQLite cache",
        );
        let retained =
            retained_entry_for_inode(&project, baseline_metadata.dev(), baseline_metadata.ino());
        assert_eq!(fs::read(&retained).unwrap(), baseline);
        assert_conflict_artifact(
            &project.artifact_for(&journal, &relative),
            &relative,
            ExpectedState::Regular {
                bytes: &baseline,
                executable: false,
            },
            ExpectedState::Regular {
                bytes: &transaction,
                executable: false,
            },
            ExpectedState::Regular {
                bytes: &transaction,
                executable: false,
            },
        );
        assert_lock_released_but_journal_retained(&project, &journal);
        assert_retained_root_excluded(&project);
    }
}

#[test]
fn occupied_or_symlinked_retention_destination_is_never_followed_or_overwritten() {
    for collision in ["regular", "symlink"] {
        let project = Project::new(&format!("retention-destination-{collision}"));
        project.init();
        let id = added_id(&project.rem_ok(&[
            "add",
            "--short",
            "# Retention destination baseline\nno-clobber and no-follow are mandatory",
        ]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let head_before = project.head();
        let cache_before = fs::read(project.index_path()).unwrap();
        let outside = project
            .root
            .join(format!("retention-outside-{collision}.bin"));
        let outside_bytes = b"outside retention sentinel remains byte exact\0\xff\n";
        fs::write(&outside, outside_bytes).unwrap();
        let collision_bytes = b"occupied retained-entry destination\n";
        let collision_command = if collision == "regular" {
            "printf '%s\\n' 'occupied retained-entry destination' > \"$operation/entry\""
                .to_string()
        } else {
            format!("ln -s '{}' \"$operation/entry\"", outside.display())
        };
        let callback = project.write_executable(
            &format!("retention-destination-{collision}.sh"),
            &format!(
                "#!/bin/sh\ntest \"$1\" = after-quarantine-validation-before-retention || exit 78\nmanifest=$(find '{}' -type f -name manifest.toml -print | head -n 1)\ntest -n \"$manifest\" || exit 79\noperation=$(dirname \"$manifest\")\n{} || exit 80\n",
                project.retained_root().display(),
                collision_command,
            ),
        );

        let output = project.rem_with_transaction_hook(
            &[
                "update",
                &id,
                "# Retention destination M\nnever clobber an occupied evidence path",
            ],
            "after-quarantine-validation-before-retention",
            &callback,
        );
        assert!(
            !output.status.success(),
            "{collision} destination collision was overwritten"
        );
        let error = output_text(&output);
        assert!(
            error.contains("retained")
                || error.contains("no-replace")
                || error.contains("occupied"),
            "unexpected {collision} destination error: {error}"
        );
        assert_eq!(fs::read(&outside).unwrap(), outside_bytes, "{collision}");
        assert_eq!(project.head(), head_before, "{collision}");
        assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
        assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            &format!("{collision} destination SQLite cache"),
        );
        let journal = project.pending_journal();
        assert!(
            find_regular_file_with_bytes(&journal.join("namespace"), &baseline).is_some(),
            "{collision} destination collision lost the source quarantine"
        );
        let entries = retained_entries(&project.retained_root());
        assert_eq!(entries.len(), 1, "{collision}");
        if collision == "regular" {
            assert_eq!(fs::read(&entries[0]).unwrap(), collision_bytes);
        } else {
            assert!(
                fs::symlink_metadata(&entries[0])
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read_link(&entries[0]).unwrap(), outside);
        }
        assert_lock_released_but_journal_retained(&project, &journal);
        assert_retained_root_excluded(&project);

        let recovery = project.rem(&["recover"]);
        assert!(
            !recovery.status.success(),
            "{collision} destination collision was accepted by recovery"
        );
        assert_eq!(fs::read(&outside).unwrap(), outside_bytes, "{collision}");
        assert_eq!(project.head(), head_before, "{collision}");
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            &format!("post-recovery {collision} SQLite cache"),
        );
        assert_lock_released_but_journal_retained(&project, &journal);
    }
}

#[test]
fn retention_destination_ancestry_swap_never_redirects_the_quarantined_inode() {
    for replacement in ["empty-directory", "symlink-directory"] {
        let project = Project::new(&format!("retention-ancestry-{replacement}"));
        project.init();
        let id = added_id(&project.rem_ok(&[
            "add",
            "--short",
            "# Retention ancestry baseline\nreopen destination ancestry after the final hook",
        ]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let baseline_metadata = fs::metadata(&path).unwrap();
        let head_before = project.head();
        let cache_before = fs::read(project.index_path()).unwrap();
        let moved_operation = project.root.join(format!("moved-operation-{replacement}"));
        let outside = project.root.join(format!("outside-ancestry-{replacement}"));
        fs::create_dir(&outside).unwrap();
        let outside_sentinel = outside.join("sentinel.bin");
        let outside_bytes = b"outside ancestry sentinel remains exact\0\xff\n";
        fs::write(&outside_sentinel, outside_bytes).unwrap();
        let replacement_command = if replacement == "empty-directory" {
            "mkdir \"$operation\"".to_string()
        } else {
            format!("ln -s '{}' \"$operation\"", outside.display())
        };
        let callback = project.write_executable(
            &format!("retention-ancestry-{replacement}.sh"),
            &format!(
                "#!/bin/sh\ntest \"$1\" = after-quarantine-validation-before-retention || exit 81\nmanifest=$(find '{}' -type f -name manifest.toml -print | head -n 1)\ntest -n \"$manifest\" || exit 82\noperation=$(dirname \"$manifest\")\nmv \"$operation\" '{}' || exit 83\n{} || exit 84\n",
                project.retained_root().display(),
                moved_operation.display(),
                replacement_command,
            ),
        );

        let output = project.rem_with_transaction_hook(
            &[
                "update",
                &id,
                "# Retention ancestry M\nnever move source through a replaced destination ancestor",
            ],
            "after-quarantine-validation-before-retention",
            &callback,
        );
        assert!(
            !output.status.success(),
            "{replacement} ancestry swap redirected the retention move"
        );
        let error = output_text(&output);
        assert!(
            error.contains("retained")
                || error.contains("destination")
                || error.contains("changed")
                || error.contains("failed to write"),
            "unexpected {replacement} ancestry error: {error}"
        );
        assert!(moved_operation.join("manifest.toml").is_file());
        assert!(
            !moved_operation.join("entry").exists(),
            "{replacement} swap moved the source inode outside the vault"
        );
        assert_eq!(fs::read(&outside_sentinel).unwrap(), outside_bytes);
        assert_eq!(project.head(), head_before);
        assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
        assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            &format!("{replacement} ancestry SQLite cache"),
        );
        let journal = project.pending_journal();
        let quarantine = find_regular_file_with_bytes(&journal.join("namespace"), &baseline)
            .expect("ancestry swap removed the transaction quarantine");
        let quarantine_metadata = fs::metadata(&quarantine).unwrap();
        assert_eq!(
            (quarantine_metadata.dev(), quarantine_metadata.ino()),
            (baseline_metadata.dev(), baseline_metadata.ino()),
            "{replacement} ancestry swap changed the source inode binding"
        );
        assert_lock_released_but_journal_retained(&project, &journal);
        assert_retained_root_excluded(&project);
    }
}

#[test]
fn external_restore_crashes_block_mutation_and_recover_the_external_inode_by_provenance() {
    for failpoint in [
        "after-namespace-quarantine-rename",
        "after-retained-manifest-durable-before-entry-rename",
        "after-quarantine-retention-rename",
        "after-retained-binding-durable-before-intent-clear",
    ] {
        let project = Project::new(&format!("external-restore-crash-{failpoint}"));
        project.init();
        let id = added_id(&project.rem_ok(&[
            "add",
            "--short",
            "# External crash A\ncommitted bytes restored only after durable provenance",
        ]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let external = vec![b'C'; baseline.len()];
        fs::write(&path, &external).unwrap();
        let external_metadata = fs::metadata(&path).unwrap();
        let head_before = project.head();
        let index_tree_before = project.git_ok(&["write-tree"]);
        let raw_git_index_before = fs::read(project.vault.join(".git/index")).unwrap();
        let cache_before = fs::read(project.index_path()).unwrap();
        let approval = format!("add:{}", project.vault.display());

        let crashed = project.rem_at_failpoint(
            failpoint,
            &[
                "add",
                "--short",
                "--restore-external",
                "--approve-restore-external",
                &approval,
                "# Never added after external crash\nowner recovery must run first",
            ],
        );
        assert_eq!(
            crashed.status.code(),
            Some(86),
            "{failpoint} did not crash:\n{}",
            output_text(&crashed)
        );
        let pending = pending_external_restore_directories(&project);
        assert_eq!(pending.len(), 1, "{failpoint}");
        let state_after_crash = fs::symlink_metadata(&path).ok();
        if failpoint == "after-namespace-quarantine-rename" {
            assert!(
                state_after_crash.is_none(),
                "prepublication external restore unexpectedly published A"
            );
        } else {
            assert_eq!(fs::read(&path).unwrap(), baseline, "{failpoint}");
        }
        assert_eq!(project.head(), head_before, "{failpoint}");
        assert_eq!(project.git_ok(&["write-tree"]), index_tree_before);
        assert_file_bytes(
            &project.vault.join(".git/index"),
            &raw_git_index_before,
            &format!("{failpoint} crashed external raw Git index"),
        );
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            &format!("{failpoint} crashed external SQLite cache"),
        );

        let blocked = project.rem(&[
            "add",
            "--short",
            "# Blocked while external restore is pending\nnever execute this mutation",
        ]);
        assert!(
            !blocked.status.success(),
            "{failpoint} allowed mutation with pending external-restore evidence"
        );
        let blocked_error = output_text(&blocked);
        assert!(
            blocked_error.contains("external-restore")
                && (blocked_error.contains("recover") || blocked_error.contains("pending")),
            "unexpected {failpoint} pending-owner error: {blocked_error}"
        );
        assert_eq!(
            pending_external_restore_directories(&project),
            pending,
            "blocked mutation changed external-restore evidence"
        );
        project.permit_recovery_after_observed_child_exit();

        let recovery = project.rem(&["recover"]);
        assert!(
            recovery.status.success(),
            "{failpoint} external recovery failed:\n{}",
            output_text(&recovery)
        );
        assert!(
            pending_external_restore_directories(&project).is_empty(),
            "{failpoint} left external owner evidence"
        );
        assert_eq!(project.head(), head_before, "{failpoint}");
        assert_file_bytes(
            &project.vault.join(".git/index"),
            &raw_git_index_before,
            &format!("{failpoint} recovered external raw Git index"),
        );
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            &format!("{failpoint} recovered external SQLite cache"),
        );
        if failpoint == "after-namespace-quarantine-rename" {
            assert_eq!(
                fs::read(&path).unwrap(),
                external,
                "prepublication recovery did not restore external C"
            );
            let metadata = fs::metadata(&path).unwrap();
            assert_eq!(
                (metadata.dev(), metadata.ino()),
                (external_metadata.dev(), external_metadata.ino()),
                "prepublication recovery replaced external C's inode"
            );
        } else {
            assert_eq!(fs::read(&path).unwrap(), baseline, "{failpoint}");
            let retained = retained_entry_for_inode(
                &project,
                external_metadata.dev(),
                external_metadata.ino(),
            );
            assert_eq!(fs::read(&retained).unwrap(), external, "{failpoint}");
            assert_retained_manifest(
                &retained,
                &relative,
                &external,
                external_metadata.dev(),
                external_metadata.ino(),
            );
        }
        assert!(
            memory_files(&project.vault)
                .iter()
                .all(|candidate| candidate == &path),
            "{failpoint} executed the blocked add mutation"
        );
        project.assert_no_transaction_residue();
        project.assert_no_recovery_conflicts();
        assert_complete_retained_operations(&project);
        assert_retained_root_excluded(&project);
    }
}

#[test]
fn external_restore_owner_publication_and_retirement_crashes_are_idempotently_cleaned() {
    for failpoint in [
        "after-external-restore-manifest-durable-before-owner-publish",
        "after-external-restore-owner-retired-before-cleanup",
        "after-external-restore-cleanup-manifest-removed",
    ] {
        let project = Project::new(&format!("external-owner-lifecycle-{failpoint}"));
        project.init();
        let id = added_id(&project.rem_ok(&[
            "add",
            "--short",
            "# External lifecycle A\nowner state survives every durable transition",
        ]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let external = vec![b'C'; baseline.len()];
        fs::write(&path, &external).unwrap();
        let external_metadata = fs::metadata(&path).unwrap();
        let head_before = project.head();
        let index_tree_before = project.git_ok(&["write-tree"]);
        let raw_git_index_before = fs::read(project.vault.join(".git/index")).unwrap();
        let cache_before = fs::read(project.index_path()).unwrap();
        let approval = format!("add:{}", project.vault.display());

        let crashed = project.rem_at_failpoint(
            failpoint,
            &[
                "add",
                "--short",
                "--restore-external",
                "--approve-restore-external",
                &approval,
                "# Never added after lifecycle crash\nrecovery owns cleanup",
            ],
        );
        assert_eq!(
            crashed.status.code(),
            Some(86),
            "{failpoint} did not crash:\n{}",
            output_text(&crashed)
        );
        let pending = external_restore_recovery_directories(&project);
        assert_eq!(pending.len(), 1, "{failpoint}");
        if failpoint.contains("before-owner-publish") {
            assert!(
                pending[0]
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".external-restore-preparing-"))
            );
            assert_eq!(fs::read(&path).unwrap(), external);
        } else {
            assert!(
                pending[0]
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".external-restore-cleanup-"))
            );
            assert_eq!(fs::read(&path).unwrap(), baseline);
        }
        assert_eq!(project.head(), head_before);
        assert_eq!(project.git_ok(&["write-tree"]), index_tree_before);
        assert_file_bytes(
            &project.vault.join(".git/index"),
            &raw_git_index_before,
            &format!("{failpoint} lifecycle raw Git index"),
        );
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            &format!("{failpoint} lifecycle SQLite cache"),
        );

        let blocked = project.rem(&[
            "add",
            "--short",
            "# Blocked lifecycle mutation\nexternal owner cleanup is pending",
        ]);
        assert!(
            !blocked.status.success(),
            "{failpoint} did not block mutation"
        );
        assert_eq!(external_restore_recovery_directories(&project), pending);
        project.permit_recovery_after_observed_child_exit();
        let recovery = project.rem(&["recover"]);
        assert!(
            recovery.status.success(),
            "{failpoint} lifecycle recovery failed:\n{}",
            output_text(&recovery)
        );
        assert!(external_restore_recovery_directories(&project).is_empty());
        if failpoint.contains("before-owner-publish") {
            assert_eq!(fs::read(&path).unwrap(), external);
            let metadata = fs::metadata(&path).unwrap();
            assert_eq!(
                (metadata.dev(), metadata.ino()),
                (external_metadata.dev(), external_metadata.ino())
            );
            assert!(retained_entries(&project.retained_root()).is_empty());
        } else {
            assert_eq!(fs::read(&path).unwrap(), baseline);
            let retained = retained_entry_for_inode(
                &project,
                external_metadata.dev(),
                external_metadata.ino(),
            );
            assert_eq!(fs::read(&retained).unwrap(), external);
            assert_retained_manifest(
                &retained,
                &relative,
                &external,
                external_metadata.dev(),
                external_metadata.ino(),
            );
        }
        assert_eq!(project.head(), head_before);
        assert_eq!(project.git_ok(&["write-tree"]), index_tree_before);
        assert_file_bytes(
            &project.vault.join(".git/index"),
            &raw_git_index_before,
            &format!("{failpoint} recovered lifecycle raw Git index"),
        );
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            &format!("{failpoint} recovered lifecycle SQLite cache"),
        );
        assert!(
            memory_files(&project.vault)
                .iter()
                .all(|candidate| candidate == &path),
            "{failpoint} executed a blocked add"
        );
        project.assert_no_transaction_residue();
        project.assert_no_recovery_conflicts();
        assert_complete_retained_operations(&project);
        assert_retained_root_excluded(&project);
    }
}

#[test]
fn unbound_or_mismatched_external_restore_owner_evidence_is_preserved_without_namespace_changes() {
    for variant in [
        "missing-manifest",
        "mismatched-manifest",
        "path-mismatch",
        "extra-intent",
    ] {
        let project = Project::new(&format!("external-owner-{variant}"));
        project.init();
        let target_relative = format!("crafted-{variant}-target.bin");
        let target = project.vault.join(&target_relative);
        let quarantine = b"crafted external owner quarantine remains exact\0\xff\n";
        let owner =
            write_external_restore_owner_fixture(&project, variant, &target_relative, quarantine);
        let head_before = project.head();
        let index_tree_before = project.git_ok(&["write-tree"]);
        let index_semantics_before = project.git_ok(&["ls-files", "--stage", "-v"]);
        let cache_before = fs::read(project.index_path()).unwrap();
        let owner_before = snapshot_regular_files(&owner);

        let blocked = project.rem(&[
            "add",
            "--short",
            "# Must not run with unbound external owner\nrecover binding first",
        ]);
        assert!(
            !blocked.status.success(),
            "{variant} owner evidence did not block mutation"
        );
        assert!(!target.exists(), "{variant} mutation populated target");
        assert_eq!(snapshot_regular_files(&owner), owner_before, "{variant}");

        let recovery = project.rem(&["recover"]);
        assert!(
            !recovery.status.success(),
            "{variant} external owner evidence was accepted"
        );
        let error = output_text(&recovery);
        assert!(
            error.contains("external-restore")
                && (error.contains("manifest")
                    || error.contains("owner")
                    || error.contains("binding")),
            "unexpected {variant} owner error: {error}"
        );
        assert!(!target.exists(), "{variant} recovery populated target");
        assert_eq!(
            snapshot_regular_files(&owner),
            owner_before,
            "{variant} recovery changed crafted owner evidence"
        );
        assert_eq!(project.head(), head_before, "{variant}");
        assert_eq!(project.git_ok(&["write-tree"]), index_tree_before);
        assert_eq!(
            project.git_ok(&["ls-files", "--stage", "-v"]),
            index_semantics_before
        );
        assert_file_bytes(
            &project.index_path(),
            &cache_before,
            &format!("{variant} owner SQLite cache"),
        );
        assert!(owner.is_dir(), "{variant} owner directory was removed");
        assert!(project.pending_journals().is_empty());
    }
}

#[test]
fn owned_create_parent_symlink_swap_at_final_publish_never_escapes_vault() {
    let project = Project::new("owned-create-parent-symlink-swap");
    project.init();
    let short_dir = project.vault.join("memories/short");
    let moved_short_dir = project.root.join("original-short-directory");
    let external_parent = project.root.join("outside-create-parent");
    fs::create_dir(&external_parent).unwrap();
    let outside_sentinel = external_parent.join("outside-sentinel.bin");
    let outside_bytes = b"outside create sentinel remains exact\0\xff\n";
    fs::write(&outside_sentinel, outside_bytes).unwrap();
    let callback = project.write_executable(
        "owned-create-parent-swap.sh",
        &format!(
            "#!/bin/sh\ntest \"$1\" = after-owned-create-recheck-before-namespace-move || exit 76\nmv '{}' '{}' || exit 77\nln -s '{}' '{}' || exit 78\n",
            short_dir.display(),
            moved_short_dir.display(),
            external_parent.display(),
            short_dir.display(),
        ),
    );
    let head_before = project.head();
    let reflog_before = project.git_ok(&["reflog", "--format=%H"]);
    let cache_before = fs::read(project.index_path()).unwrap();

    let output = project.rem_with_transaction_hook(
        &[
            "add",
            "--short",
            "# Parent swap create\nnever create through a replaced intermediate parent",
        ],
        "after-owned-create-recheck-before-namespace-move",
        &callback,
    );
    assert!(!output.status.success(), "parent-swap create succeeded");
    let journal = project.pending_journal();
    let journal_value = parse_toml_bytes(&fs::read(journal.join("journal.toml")).unwrap());
    let write_set = journal_value
        .get("write_set")
        .and_then(toml::Value::as_array)
        .expect("create journal omitted its write set");
    let encoded = write_set
        .iter()
        .filter_map(|entry| toml_string(entry, "path"))
        .find(|path| path.starts_with("utf8:memories/short/") && path.ends_with(".md"))
        .expect("create journal omitted its owned memory path")
        .to_owned();
    let relative = encoded
        .strip_prefix("utf8:")
        .expect("owned memory path used an unexpected encoding")
        .to_owned();
    assert_recovery_conflict_failure(&output, &relative);
    assert!(
        fs::symlink_metadata(&short_dir)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&short_dir).unwrap(), external_parent);
    assert_eq!(fs::read(&outside_sentinel).unwrap(), outside_bytes);
    let outside_entries = fs::read_dir(&external_parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(
        outside_entries,
        vec![OsString::from("outside-sentinel.bin")],
        "owned create escaped through the swapped parent"
    );
    assert!(
        fs::read_dir(&moved_short_dir).unwrap().next().is_none(),
        "owned create published M into the displaced original parent"
    );
    assert_eq!(project.head(), head_before);
    assert_eq!(project.git_ok(&["reflog", "--format=%H"]), reflog_before);
    assert_git_path_absent(&project, &relative);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "create-parent-swap SQLite cache",
    );
    let artifact = project.artifact_for(&journal, &relative);
    let transaction = fs::read(artifact.join("transaction"))
        .expect("create parent-swap artifact omitted desired M");
    assert!(bytes_contain(
        &transaction,
        b"never create through a replaced intermediate parent"
    ));
    assert_conflict_artifact(
        &artifact,
        &relative,
        ExpectedState::Absent,
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Other,
    );
    assert_eq!(fs::read(&outside_sentinel).unwrap(), outside_bytes);
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn owned_create_divergence_preserves_both_created_byte_streams_without_staging_external() {
    let project = Project::new("owned-create");
    project.init();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    let external = b"external sync bytes: owned create\n";
    project.install_hook(
        "pre-commit",
        "#!/bin/sh\ntarget=$(find memories/short -type f -name '*.md' -print | head -n 1)\ntest -n \"$target\" || exit 91\nprintf '%s\n' \"$target\" > .git/rem-target-capture\ncp \"$target\" .git/rem-transaction-capture\nprintf '%s' 'external sync bytes: owned create\n' > \"$target\"\nexit 0\n",
    );

    let output = project.rem(&[
        "add",
        "--short",
        "# Transaction create\ntransaction-owned-create",
    ]);
    assert!(
        !output.status.success(),
        "concurrent create unexpectedly succeeded"
    );
    let relative = fs::read_to_string(project.vault.join(".git/rem-target-capture"))
        .unwrap()
        .trim()
        .to_owned();
    assert_recovery_conflict_failure(&output, &relative);
    let path = project.vault.join(&relative);
    let transaction = fs::read(project.vault.join(".git/rem-transaction-capture")).unwrap();
    assert!(bytes_contain(&transaction, b"transaction-owned-create"));
    assert_eq!(fs::read(&path).unwrap(), external);
    assert_file_bytes(&project.index_path(), &index_before, "SQLite rollback");
    project.assert_head_and_git_index(&head_before);
    assert_git_path_absent(&project, &relative);

    let journal = project.pending_journal();
    let artifact = project.artifact_for(&journal, &relative);
    assert_conflict_artifact(
        &artifact,
        &relative,
        ExpectedState::Absent,
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn owned_delete_divergence_preserves_recreated_external_path_and_deleted_transaction_state() {
    let project = Project::new("owned-delete");
    project.init();
    let id =
        added_id(&project.rem_ok(&["add", "--short", "# Delete baseline\nkeep exact baseline"]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    let external = b"external recreation after transaction delete\n";
    project.install_hook(
        "pre-commit",
        &format!(
            "#!/bin/sh\ntest ! -e '{relative}' || exit 92\nprintf '%s' 'external recreation after transaction delete\n' > '{relative}'\nexit 0\n"
        ),
    );

    let output = project.rem(&["delete", &id]);
    assert_recovery_conflict_failure(&output, &relative);
    assert_eq!(fs::read(&path).unwrap(), external);
    assert_file_bytes(&project.index_path(), &index_before, "SQLite rollback");
    project.assert_head_and_git_index(&head_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);

    let journal = project.pending_journal();
    let artifact = project.artifact_for(&journal, &relative);
    assert_conflict_artifact(
        &artifact,
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Absent,
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn unowned_hook_path_is_preserved_as_a_recovery_conflict_and_never_committed() {
    let project = Project::new("unowned-hook");
    project.init();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    let relative = "attachments/external-unowned.bin";
    let external = b"external unowned hook payload\n";
    project.install_hook(
        "pre-commit",
        "#!/bin/sh\nmkdir -p attachments\nprintf '%s' 'external unowned hook payload\n' > attachments/external-unowned.bin\nexit 0\n",
    );

    let output = project.rem(&["add", "--short", "# Owned add\nrollback only rem bytes"]);
    assert_recovery_conflict_failure(&output, relative);
    assert_eq!(fs::read(project.vault.join(relative)).unwrap(), external);
    assert_file_bytes(&project.index_path(), &index_before, "SQLite rollback");
    project.assert_head_and_git_index(&head_before);
    assert_git_path_absent(&project, relative);
    assert!(!git_log_all(&project).contains("external unowned hook payload"));

    let journal = project.pending_journal();
    assert_conflict_artifact(
        &project.artifact_for(&journal, relative),
        relative,
        ExpectedState::Absent,
        ExpectedState::Absent,
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn staged_hook_injection_is_preserved_in_git_index_worktree_and_recovery_artifact() {
    let project = Project::new("staged-hook");
    project.init();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    let relative = "hook-staged-external.md";
    let external = b"externally staged hook bytes\n";
    project.install_hook(
        "pre-commit",
        "#!/bin/sh\nprintf '%s' 'externally staged hook bytes\n' > hook-staged-external.md\ngit add -- hook-staged-external.md\ngit write-tree > .git/rem-staged-hook-tree\nexit 0\n",
    );

    let output = project.rem(&["add", "--short", "# Owned tree\npin the pre-hook tree"]);
    assert_recovery_conflict_failure(&output, relative);
    assert_eq!(fs::read(project.vault.join(relative)).unwrap(), external);
    assert_file_bytes(&project.index_path(), &index_before, "SQLite rollback");
    assert_eq!(
        project.head(),
        head_before,
        "rem commit was not rolled back"
    );
    assert!(
        !project
            .git(&["cat-file", "-e", &format!("HEAD:{relative}")])
            .status
            .success(),
        "external staged path entered baseline HEAD"
    );
    assert_eq!(
        git_object(&project, &format!(":{relative}")),
        external,
        "rollback overwrote the external writer's staged bytes"
    );
    assert_eq!(
        project.git_ok(&["write-tree"]).trim(),
        fs::read_to_string(project.vault.join(".git/rem-staged-hook-tree"))
            .unwrap()
            .trim(),
        "rollback rewrote the externally diverged raw Git index"
    );
    let staged = project
        .git_ok(&["diff", "--cached", "--name-only"])
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(
        staged.len(),
        2,
        "fail-closed index must preserve both staged streams: {staged:?}"
    );
    assert!(staged.iter().any(|path| path == relative), "{staged:?}");
    let transaction_path = staged
        .iter()
        .find(|path| path.starts_with("memories/short/") && path.ends_with(".md"))
        .expect("transaction-staged memory disappeared from divergent index");
    assert!(bytes_contain(
        &git_object(&project, &format!(":{transaction_path}")),
        b"pin the pre-hook tree"
    ));
    assert!(!git_log_all(&project).contains("externally staged hook bytes"));

    let journal = project.pending_journal();
    assert_conflict_artifact(
        &project.artifact_for(&journal, relative),
        relative,
        ExpectedState::Absent,
        ExpectedState::Absent,
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn rollback_preserves_skip_worktree_assume_unchanged_and_intent_to_add_entries() {
    let project = Project::new("git-index-entry-flags");
    project.init();
    for (relative, bytes) in [
        ("skip-worktree.md", b"skip-worktree baseline\n".as_slice()),
        (
            "assume-unchanged.md",
            b"assume-unchanged baseline\n".as_slice(),
        ),
    ] {
        fs::write(project.vault.join(relative), bytes).unwrap();
        project.git_ok(&["add", "--", relative]);
    }
    project.git_ok(&[
        "-c",
        "user.name=index-fixture",
        "-c",
        "user.email=index-fixture@example.invalid",
        "commit",
        "-m",
        "add index flag fixtures",
    ]);
    project.git_ok(&["update-index", "--skip-worktree", "--", "skip-worktree.md"]);
    project.git_ok(&[
        "update-index",
        "--assume-unchanged",
        "--",
        "assume-unchanged.md",
    ]);
    let intent_relative = "intent-to-add.md";
    let intent_bytes = b"intent-to-add external worktree bytes\n";
    fs::write(project.vault.join(intent_relative), intent_bytes).unwrap();
    project.git_ok(&["add", "--intent-to-add", "--", intent_relative]);

    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();
    let status_before = project.git_ok(&["status", "--short"]);
    let index_semantics_before = git_index_semantics(
        &project,
        &["skip-worktree.md", "assume-unchanged.md", intent_relative],
    );
    assert!(
        index_semantics_before
            .lines()
            .any(|line| line.starts_with('S') && line.ends_with("skip-worktree.md")),
        "fixture did not set skip-worktree: {index_semantics_before}"
    );
    assert!(
        index_semantics_before
            .lines()
            .any(|line| line.starts_with('h') && line.ends_with("assume-unchanged.md")),
        "fixture did not set assume-unchanged: {index_semantics_before}"
    );
    let intent_debug_before = project.git_ok(&["ls-files", "--debug", "--", intent_relative]);
    assert!(
        intent_debug_before.contains("flags: 2000"),
        "fixture did not create an intent-to-add entry: {intent_debug_before}"
    );

    project.install_hook(
        "pre-commit",
        "#!/bin/sh\nbaseline=$(find .rem/tx -mindepth 2 -maxdepth 2 -type f -name git-index.baseline -print | head -n 1)\ntest -n \"$baseline\" || exit 91\ncp \"$baseline\" .git/rem-index-flags-raw-baseline || exit 92\nexit 1\n",
    );
    let output = project.rem(&[
        "add",
        "--short",
        "--accept-external",
        "# Index flags rollback\ntransaction must not normalize external cache bits",
    ]);
    assert!(
        !output.status.success(),
        "failing hook unexpectedly committed"
    );
    let error = output_text(&output);
    assert!(
        error.contains("git commit failed") || error.contains("pre-commit"),
        "unexpected hook error: {error}"
    );
    assert_eq!(project.head(), head_before);
    assert_eq!(project.git_ok(&["status", "--short"]), status_before);
    assert_eq!(
        git_index_semantics(
            &project,
            &["skip-worktree.md", "assume-unchanged.md", intent_relative],
        ),
        index_semantics_before,
        "rollback normalized Git index flags or staged entries"
    );
    assert_eq!(
        project.git_ok(&["ls-files", "--debug", "--", intent_relative]),
        intent_debug_before,
        "rollback lost intent-to-add extended flags"
    );
    assert_eq!(
        fs::read(project.vault.join(".git/index")).unwrap(),
        fs::read(project.vault.join(".git/rem-index-flags-raw-baseline")).unwrap(),
        "rollback did not restore the journal's exact raw Git index baseline"
    );
    assert_eq!(
        fs::read(project.vault.join(intent_relative)).unwrap(),
        intent_bytes
    );
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "index-flags rollback SQLite cache",
    );
    assert!(!git_log_all(&project).contains("transaction must not normalize"));
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn hook_flag_only_raw_index_divergence_is_preserved_with_transaction_staging() {
    let project = Project::new("hook-flag-only-index-divergence");
    project.init();
    let flag_relative = "external-flag-only.md";
    let flag_bytes = b"tracked bytes for external index flag\n";
    fs::write(project.vault.join(flag_relative), flag_bytes).unwrap();
    project.git_ok(&["add", "--", flag_relative]);
    project.git_ok(&[
        "-c",
        "user.name=flag-fixture",
        "-c",
        "user.email=flag-fixture@example.invalid",
        "commit",
        "-m",
        "add flag-only index fixture",
    ]);
    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();
    assert!(
        project
            .git_ok(&["ls-files", "-v", "--", flag_relative])
            .starts_with('H')
    );
    project.install_hook(
        "pre-commit",
        "#!/bin/sh\ngit update-index --skip-worktree -- external-flag-only.md || exit 81\ngit write-tree > .git/rem-flag-only-tree-C || exit 82\ncp .git/index .git/rem-flag-only-index-C || exit 83\nexit 0\n",
    );

    let output = project.rem(&[
        "add",
        "--short",
        "# Flag-only index race\nraw cache bits are external state",
    ]);
    assert!(!output.status.success(), "flag-only index C was committed");
    let error = output_text(&output);
    assert!(
        error.contains("Git index")
            && (error.contains("changed")
                || error.contains("divergence")
                || error.contains("preserved")),
        "unexpected flag-only divergence error: {error}"
    );
    assert_eq!(project.head(), head_before);
    assert_eq!(
        fs::read(project.vault.join(".git/index")).unwrap(),
        fs::read(project.vault.join(".git/rem-flag-only-index-C")).unwrap(),
        "rollback rewrote flag-only raw index C"
    );
    assert_eq!(
        project.git_ok(&["write-tree"]).trim(),
        fs::read_to_string(project.vault.join(".git/rem-flag-only-tree-C"))
            .unwrap()
            .trim()
    );
    assert!(
        project
            .git_ok(&["ls-files", "-v", "--", flag_relative])
            .starts_with('S'),
        "external skip-worktree flag disappeared"
    );
    assert_eq!(
        git_object(&project, &format!(":{flag_relative}")),
        flag_bytes
    );
    let staged = project
        .git_ok(&["diff", "--cached", "--name-only"])
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let transaction_path = staged
        .iter()
        .find(|path| path.starts_with("memories/short/") && path.ends_with(".md"))
        .expect("raw C lost transaction-staged memory");
    assert!(bytes_contain(
        &git_object(&project, &format!(":{transaction_path}")),
        b"raw cache bits are external state"
    ));
    assert!(memory_files(&project.vault).is_empty());
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "flag-only index divergence SQLite cache",
    );
    let journal = project.pending_journal();
    project.assert_no_recovery_conflicts();
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn post_commit_external_descendant_is_never_reset_or_falsely_finalized_by_rem() {
    let project = Project::new("post-commit-head");
    project.init();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    let relative = "post-commit-external.md";
    let external = b"external post-commit topology bytes\n";
    project.install_hook(
        "post-commit",
        "#!/bin/sh\nguard=$(git rev-parse --git-path rem-external-head-guard)\nmarker=$(git rev-parse --git-path rem-external-head)\nif test -f \"$guard\"; then exit 0; fi\n: > \"$guard\"\nprintf '%s' 'external post-commit topology bytes\n' > post-commit-external.md\ngit add -- post-commit-external.md\ngit -c user.name=external -c user.email=external@example.invalid commit -m 'external topology race'\nstatus=$?\nif test \"$status\" -eq 0; then git rev-parse HEAD > \"$marker\"; fi\nrm -f \"$guard\"\nexit \"$status\"\n",
    );

    let output = project.rem(&[
        "add",
        "--short",
        "# Owned topology\nrollback exact rem commit",
    ]);
    assert!(!output.status.success(), "external HEAD race was accepted");
    let error = output_text(&output);
    assert!(
        error.contains("commit or commit topology")
            || error.contains("HEAD")
            || error.contains("refusing"),
        "unexpected topology-race error: {error}"
    );
    let external_head = fs::read_to_string(project.vault.join(".git/rem-external-head"))
        .unwrap()
        .trim()
        .to_owned();
    assert_ne!(external_head, head_before);
    assert_eq!(
        project.head(),
        external_head,
        "rem reset an external commit"
    );
    let rem_parent = project.git_ok(&["rev-parse", "HEAD^"]).trim().to_owned();
    assert_ne!(rem_parent, head_before, "hook did not create a descendant");
    assert_eq!(
        project
            .git_ok(&["show", "-s", "--format=%s", "HEAD"])
            .trim(),
        "external topology race"
    );
    assert_eq!(fs::read(project.vault.join(relative)).unwrap(), external);
    assert_eq!(
        git_object(&project, &format!("HEAD:{relative}")),
        external,
        "rem rewrote the external commit"
    );
    assert_eq!(
        git_object(&project, &format!(":{relative}")),
        external,
        "rem rewrote the external writer's Git index"
    );
    let rebuilt_index = fs::read(project.index_path()).unwrap();
    assert!(
        rebuilt_index != index_before,
        "reindexed transaction cache unexpectedly reverted across an unknown HEAD"
    );

    let journal = project.pending_journal();
    let raw_journal = fs::read_to_string(journal.join("journal.toml")).unwrap();
    let parsed = toml::from_str::<toml::Value>(&raw_journal).unwrap();
    assert_ne!(
        parsed.get("phase").and_then(toml::Value::as_str),
        Some("committed"),
        "rem falsely finalized a transaction whose HEAD was replaced"
    );
    assert_eq!(
        commit_device_rows(&project, &rem_parent),
        0,
        "rem recorded the unverified parent commit as finalized"
    );
    assert_eq!(
        commit_device_rows(&project, &external_head),
        0,
        "rem recorded the external commit as its own transaction"
    );
    assert_lock_released_but_journal_retained(&project, &journal);

    let stale_index = fs::read(project.index_path()).unwrap();
    let recovery = project.rem(&["recover"]);
    assert!(
        !recovery.status.success(),
        "unknown HEAD recovery succeeded"
    );
    assert_eq!(
        project.head(),
        external_head,
        "recovery reset external HEAD"
    );
    assert_eq!(fs::read(project.vault.join(relative)).unwrap(), external);
    assert_file_bytes(
        &project.index_path(),
        &stale_index,
        "unknown-HEAD recovery cache",
    );
    assert_eq!(project.pending_journals(), vec![journal]);
}

#[test]
fn post_commit_same_level_external_replacement_is_never_mistaken_for_rem_candidate() {
    let project = Project::new("post-commit-same-level-replacement");
    project.init();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    let relative = "same-level-external.md";
    let external = b"external same-level replacement bytes\n";
    project.install_hook(
        "post-commit",
        "#!/bin/sh\nguard=$(git rev-parse --git-path rem-same-level-guard)\ncandidate_marker=$(git rev-parse --git-path rem-original-candidate)\nreplacement_marker=$(git rev-parse --git-path rem-external-replacement)\nif test -f \"$guard\"; then exit 0; fi\n: > \"$guard\"\ngit rev-parse HEAD > \"$candidate_marker\" || exit 81\nbaseline=$(git rev-parse HEAD^) || exit 82\ngit reset --hard \"$baseline\" || exit 83\nprintf '%s' 'external same-level replacement bytes\n' > same-level-external.md\ngit add -- same-level-external.md || exit 84\ngit -c user.name=external -c user.email=external@example.invalid commit -m 'external same-level replacement' || exit 85\ngit rev-parse HEAD > \"$replacement_marker\" || exit 86\nrm -f \"$guard\"\nexit 0\n",
    );

    let output = project.rem(&[
        "add",
        "--short",
        "# Displaced rem candidate\nnever authorize a sibling by topology alone",
    ]);
    assert!(
        !output.status.success(),
        "same-level replacement was accepted"
    );
    let error = output_text(&output);
    assert!(
        error.contains("commit or commit topology")
            || error.contains("HEAD")
            || error.contains("refusing"),
        "unexpected same-level replacement error: {error}"
    );

    let rem_candidate = fs::read_to_string(project.vault.join(".git/rem-original-candidate"))
        .unwrap()
        .trim()
        .to_owned();
    let external_head = fs::read_to_string(project.vault.join(".git/rem-external-replacement"))
        .unwrap()
        .trim()
        .to_owned();
    assert_ne!(rem_candidate, external_head);
    assert_ne!(rem_candidate, head_before);
    assert_ne!(external_head, head_before);
    assert_eq!(
        project
            .git_ok(&["rev-parse", &format!("{rem_candidate}^")])
            .trim(),
        head_before,
        "original rem candidate was not a direct child of baseline"
    );
    assert_eq!(
        project
            .git_ok(&["rev-parse", &format!("{external_head}^")])
            .trim(),
        head_before,
        "external replacement was not the intended same-level sibling"
    );
    assert_eq!(
        project.head(),
        external_head,
        "rem reset an unproven same-level external commit"
    );
    let candidate_message = project.git_ok(&["show", "-s", "--format=%B", &rem_candidate]);
    assert!(candidate_message.contains("Rem-Transaction:"));
    let external_message = project.git_ok(&["show", "-s", "--format=%B", &external_head]);
    assert!(!external_message.contains("Rem-Transaction:"));
    assert_eq!(
        external_message.lines().next(),
        Some("external same-level replacement")
    );
    assert_eq!(fs::read(project.vault.join(relative)).unwrap(), external);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), external);
    assert_eq!(git_object(&project, &format!(":{relative}")), external);
    assert_eq!(project.git_ok(&["status", "--short"]), "");
    assert!(
        memory_files(&project.vault).is_empty(),
        "displaced rem memory remained in worktree"
    );

    let stale_index = fs::read(project.index_path()).unwrap();
    assert!(
        stale_index != index_before,
        "transaction-rebuilt SQLite cache was unexpectedly changed while refusing HEAD"
    );
    let journal = project.pending_journal();
    let journal_path = journal.join("journal.toml");
    let journal_before_recovery = fs::read(&journal_path).unwrap();
    let parsed =
        toml::from_str::<toml::Value>(std::str::from_utf8(&journal_before_recovery).unwrap())
            .unwrap();
    assert_ne!(
        parsed.get("phase").and_then(toml::Value::as_str),
        Some("committed"),
        "same-level replacement was falsely finalized"
    );
    let transaction_id = journal.file_name().unwrap().to_string_lossy();
    assert!(
        candidate_message
            .lines()
            .any(|line| line == format!("Rem-Transaction: {transaction_id}")),
        "candidate trailer does not bind the retained journal"
    );
    assert_eq!(commit_device_rows(&project, &rem_candidate), 0);
    assert_eq!(commit_device_rows(&project, &external_head), 0);
    assert_lock_released_but_journal_retained(&project, &journal);

    let git_index_before_recovery = project.git_ok(&["write-tree"]);
    let status_before_recovery = project.git_ok(&["status", "--short"]);
    let recovery = project.rem(&["recover"]);
    assert!(
        !recovery.status.success(),
        "same-level HEAD recovery succeeded"
    );
    let recovery_error = output_text(&recovery);
    assert!(
        recovery_error.contains("not the exact in-flight commit")
            || recovery_error.contains("HEAD")
            || recovery_error.contains("refusing"),
        "unexpected same-level recovery error: {recovery_error}"
    );
    assert_eq!(project.head(), external_head, "recovery reset sibling HEAD");
    assert_eq!(project.git_ok(&["write-tree"]), git_index_before_recovery);
    assert_eq!(
        project.git_ok(&["status", "--short"]),
        status_before_recovery
    );
    assert_eq!(fs::read(project.vault.join(relative)).unwrap(), external);
    assert_file_bytes(
        &project.index_path(),
        &stale_index,
        "same-level recovery SQLite cache",
    );
    assert_eq!(fs::read(&journal_path).unwrap(), journal_before_recovery);
    assert_eq!(project.pending_journals(), vec![journal]);
}

#[test]
fn same_level_sibling_with_expected_tree_and_copied_trailers_is_still_not_the_candidate() {
    let project = Project::new("forged-trailer-sibling");
    project.init();
    let baseline_head = project.head();
    let baseline_index = fs::read(project.index_path()).unwrap();
    project.install_hook(
        "post-commit",
        "#!/bin/sh\ncandidate=$(git rev-parse HEAD) || exit 71\nbaseline=$(git rev-parse HEAD^) || exit 72\ntree=$(git rev-parse HEAD^{tree}) || exit 73\ncandidate_marker=$(git rev-parse --git-path rem-forged-candidate)\nsibling_marker=$(git rev-parse --git-path rem-forged-sibling)\nmessage=$(git rev-parse --git-path rem-forged-message)\nprintf '%s\\n' \"$candidate\" > \"$candidate_marker\"\ngit show -s --format=%B \"$candidate\" > \"$message\" || exit 74\nsibling=$(GIT_AUTHOR_NAME=external GIT_AUTHOR_EMAIL=external@example.invalid GIT_AUTHOR_DATE='2001-01-01T00:00:00 +0000' GIT_COMMITTER_NAME=external GIT_COMMITTER_EMAIL=external@example.invalid GIT_COMMITTER_DATE='2001-01-01T00:00:00 +0000' git commit-tree \"$tree\" -p \"$baseline\" < \"$message\") || exit 75\ntest \"$sibling\" != \"$candidate\" || exit 76\nprintf '%s\\n' \"$sibling\" > \"$sibling_marker\"\ngit update-ref HEAD \"$sibling\" \"$candidate\" || exit 77\nexit 0\n",
    );

    let output = project.rem(&[
        "add",
        "--short",
        "# Exact-tree sibling\nforgeable trailers never confer rollback ownership",
    ]);
    assert!(!output.status.success(), "forged sibling was accepted");
    let error = output_text(&output);
    assert!(
        error.contains("commit or commit topology")
            || error.contains("exact")
            || error.contains("refusing"),
        "unexpected forged-sibling error: {error}"
    );

    let candidate = read_marker_oid(&project, "rem-forged-candidate");
    let sibling = read_marker_oid(&project, "rem-forged-sibling");
    assert_ne!(candidate, sibling);
    assert_eq!(project.head(), sibling, "rem reset the forged sibling");
    assert_eq!(commit_parent(&project, &candidate), baseline_head);
    assert_eq!(commit_parent(&project, &sibling), baseline_head);
    let candidate_tree = commit_tree(&project, &candidate);
    assert_eq!(commit_tree(&project, &sibling), candidate_tree);
    assert_eq!(project.git_ok(&["write-tree"]).trim(), candidate_tree);
    assert_eq!(project.git_ok(&["status", "--short"]), "");

    let candidate_message = commit_message(&project, &candidate);
    let sibling_message = commit_message(&project, &sibling);
    for trailer in ["Rem-Transaction:", "Rem-Device:"] {
        let expected = trailer_value(&candidate_message, trailer)
            .unwrap_or_else(|| panic!("candidate omitted {trailer}"));
        assert_eq!(
            trailer_value(&sibling_message, trailer),
            Some(expected),
            "sibling did not copy {trailer}"
        );
    }

    let stale_cache = fs::read(project.index_path()).unwrap();
    assert_ne!(stale_cache, baseline_index);
    let journal = project.pending_journal();
    let journal_path = journal.join("journal.toml");
    let journal_before_recovery = fs::read(&journal_path).unwrap();
    let journal_value = parse_toml_bytes(&journal_before_recovery);
    assert_eq!(
        toml_string(&journal_value, "candidate_commit_id"),
        Some(candidate.as_str())
    );
    assert_eq!(toml_string(&journal_value, "commit_id"), None);
    assert_eq!(
        toml_string(&journal_value, "expected_tree"),
        Some(candidate_tree.as_str())
    );
    assert_eq!(commit_device_rows(&project, &candidate), 0);
    assert_eq!(commit_device_rows(&project, &sibling), 0);
    assert_lock_released_but_journal_retained(&project, &journal);

    let refs_before_recovery = project.git_ok(&[
        "for-each-ref",
        "--format=%(refname) %(objectname)",
        "refs/heads",
    ]);
    let index_tree_before_recovery = project.git_ok(&["write-tree"]);
    let recovery = project.rem(&["recover"]);
    assert!(
        !recovery.status.success(),
        "forged sibling recovery succeeded"
    );
    let recovery_error = output_text(&recovery);
    assert!(
        recovery_error.contains("exact in-flight commit")
            || recovery_error.contains("HEAD")
            || recovery_error.contains("refusing"),
        "unexpected forged-sibling recovery error: {recovery_error}"
    );
    assert_eq!(project.head(), sibling);
    assert_eq!(
        project.git_ok(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ]),
        refs_before_recovery
    );
    assert_eq!(project.git_ok(&["write-tree"]), index_tree_before_recovery);
    assert_file_bytes(
        &project.index_path(),
        &stale_cache,
        "forged-sibling recovery SQLite cache",
    );
    assert_eq!(fs::read(&journal_path).unwrap(), journal_before_recovery);
    assert_eq!(project.pending_journals(), vec![journal]);
}

#[test]
fn candidate_persistence_and_ref_publication_crashes_recover_by_exact_oid() {
    for failpoint in ["after-candidate-persisted", "after-candidate-ref-update"] {
        let project = Project::new(failpoint);
        project.init();
        let id = added_id(&project.rem_ok(&[
            "add",
            "--short",
            "# Candidate crash baseline\nrestore this exact baseline",
        ]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let baseline_head = project.head();
        let baseline_symbolic_head = project.git_ok(&["symbolic-ref", "HEAD"]);
        let baseline_cache = fs::read(project.index_path()).unwrap();
        let baseline_index_tree = project.git_ok(&["write-tree"]);

        let crashed = project.rem_at_failpoint(
            failpoint,
            &[
                "update",
                &id,
                &format!("# Candidate crash\ntransaction bytes at {failpoint}"),
            ],
        );
        assert_eq!(
            crashed.status.code(),
            Some(86),
            "unexpected failpoint result at {failpoint}: {}",
            output_text(&crashed)
        );
        let transaction = fs::read(&path).unwrap();
        assert!(bytes_contain(&transaction, failpoint.as_bytes()));
        let journal = project.pending_journal();
        let journal_value = parse_toml_bytes(&fs::read(journal.join("journal.toml")).unwrap());
        assert_eq!(toml_string(&journal_value, "phase"), Some("indexed"));
        assert_eq!(toml_string(&journal_value, "commit_id"), None);
        let candidate = toml_string(&journal_value, "candidate_commit_id")
            .unwrap_or_else(|| panic!("candidate missing at {failpoint}"))
            .to_owned();
        let candidate_tree = commit_tree(&project, &candidate);
        assert_eq!(
            toml_string(&journal_value, "expected_tree"),
            Some(candidate_tree.as_str())
        );
        assert_eq!(
            commit_parent(&project, &candidate),
            baseline_head,
            "candidate parent changed at {failpoint}"
        );
        assert_eq!(
            git_object(&project, &format!("{candidate}:{relative}")),
            transaction
        );
        assert_eq!(git_object(&project, &format!(":{relative}")), transaction);
        let candidate_message = commit_message(&project, &candidate);
        assert_eq!(
            trailer_value(&candidate_message, "Rem-Transaction:"),
            journal.file_name().and_then(|id| id.to_str())
        );
        assert!(trailer_value(&candidate_message, "Rem-Device:").is_some());
        assert_eq!(commit_device_rows(&project, &candidate), 0);
        match failpoint {
            "after-candidate-persisted" => assert_eq!(
                project.head(),
                baseline_head,
                "candidate became reachable before its ref update"
            ),
            "after-candidate-ref-update" => assert_eq!(
                project.head(),
                candidate,
                "published candidate was not left at HEAD"
            ),
            _ => unreachable!(),
        }
        assert_eq!(
            project.git_ok(&["symbolic-ref", "HEAD"]),
            baseline_symbolic_head
        );
        assert_ne!(fs::read(project.index_path()).unwrap(), baseline_cache);

        project.permit_recovery_after_observed_child_exit();
        let recovered = project.rem(&["recover"]);
        assert!(
            recovered.status.success(),
            "exact candidate recovery failed at {failpoint}: {}",
            output_text(&recovered)
        );
        assert!(output_text(&recovered).contains("rolled-back"));
        assert_eq!(project.head(), baseline_head);
        assert_eq!(
            project.git_ok(&["symbolic-ref", "HEAD"]),
            baseline_symbolic_head
        );
        assert_eq!(fs::read(&path).unwrap(), baseline);
        assert_eq!(project.git_ok(&["write-tree"]), baseline_index_tree);
        assert_file_bytes(
            &project.index_path(),
            &baseline_cache,
            &format!("{failpoint} recovery SQLite cache"),
        );
        assert_eq!(commit_device_rows(&project, &candidate), 0);
        project.assert_no_transaction_residue();
        project.assert_no_recovery_conflicts();
        assert_eq!(project.git_ok(&["status", "--short"]), "");
    }
}

#[test]
fn post_publication_symbolic_head_switch_preserves_every_repository_plane() {
    let project = Project::new("symbolic-head-switch");
    project.init();
    let baseline_head = project.head();
    let baseline_cache = fs::read(project.index_path()).unwrap();
    let original_ref = project.git_ok(&["symbolic-ref", "HEAD"]).trim().to_owned();
    let switched_ref = "refs/heads/rem-external-symbolic-switch";
    project.install_hook(
        "post-commit",
        "#!/bin/sh\ncandidate=$(git rev-parse HEAD) || exit 61\nbaseline=$(git rev-parse HEAD^) || exit 62\noriginal=$(git symbolic-ref HEAD) || exit 63\nprintf '%s\\n' \"$candidate\" > \"$(git rev-parse --git-path rem-symbolic-candidate)\"\nprintf '%s\\n' \"$original\" > \"$(git rev-parse --git-path rem-symbolic-original-ref)\"\ngit update-ref refs/heads/rem-external-symbolic-switch \"$baseline\" || exit 64\ngit symbolic-ref HEAD refs/heads/rem-external-symbolic-switch || exit 65\nexit 0\n",
    );

    let output = project.rem(&[
        "add",
        "--short",
        "# Symbolic HEAD switch\npost-publication branch changes are external",
    ]);
    assert!(
        !output.status.success(),
        "symbolic HEAD switch was accepted"
    );
    let error = output_text(&output);
    assert!(
        error.contains("commit or commit topology")
            || error.contains("symbolic HEAD")
            || error.contains("refusing"),
        "unexpected symbolic-switch error: {error}"
    );

    let candidate = read_marker_oid(&project, "rem-symbolic-candidate");
    assert_eq!(
        fs::read_to_string(project.vault.join(".git/rem-symbolic-original-ref"))
            .unwrap()
            .trim(),
        original_ref
    );
    assert_eq!(
        project.git_ok(&["symbolic-ref", "HEAD"]).trim(),
        switched_ref
    );
    assert_eq!(project.head(), baseline_head);
    assert_eq!(
        project.git_ok(&["rev-parse", &original_ref]).trim(),
        candidate,
        "rollback changed the original transaction ref"
    );
    assert_eq!(
        project.git_ok(&["rev-parse", switched_ref]).trim(),
        baseline_head
    );
    let candidate_tree = commit_tree(&project, &candidate);
    assert_eq!(project.git_ok(&["write-tree"]).trim(), candidate_tree);
    let memory_paths = memory_files(&project.vault);
    assert_eq!(memory_paths.len(), 1);
    let transaction = fs::read(&memory_paths[0]).unwrap();
    assert!(bytes_contain(
        &transaction,
        b"post-publication branch changes"
    ));
    assert_ne!(fs::read(project.index_path()).unwrap(), baseline_cache);
    assert_eq!(commit_device_rows(&project, &candidate), 0);

    let journal = project.pending_journal();
    let journal_path = journal.join("journal.toml");
    let journal_before_recovery = fs::read(&journal_path).unwrap();
    let journal_value = parse_toml_bytes(&journal_before_recovery);
    assert_eq!(
        toml_string(&journal_value, "candidate_commit_id"),
        Some(candidate.as_str())
    );
    assert_eq!(toml_string(&journal_value, "commit_id"), None);
    let refs_before_recovery = project.git_ok(&[
        "for-each-ref",
        "--format=%(refname) %(objectname)",
        "refs/heads",
    ]);
    let index_tree_before_recovery = project.git_ok(&["write-tree"]);
    let status_before_recovery = project.git_ok(&["status", "--short"]);
    let cache_before_recovery = fs::read(project.index_path()).unwrap();
    assert_lock_released_but_journal_retained(&project, &journal);

    let recovery = project.rem(&["recover"]);
    assert!(
        !recovery.status.success(),
        "symbolic-switch recovery succeeded"
    );
    let recovery_error = output_text(&recovery);
    assert!(
        recovery_error.contains("symbolic HEAD") && recovery_error.contains("refusing"),
        "unexpected symbolic-switch recovery error: {recovery_error}"
    );
    assert_eq!(
        project.git_ok(&["symbolic-ref", "HEAD"]).trim(),
        switched_ref
    );
    assert_eq!(project.head(), baseline_head);
    assert_eq!(
        project.git_ok(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ]),
        refs_before_recovery
    );
    assert_eq!(project.git_ok(&["write-tree"]), index_tree_before_recovery);
    assert_eq!(
        project.git_ok(&["status", "--short"]),
        status_before_recovery
    );
    assert_eq!(fs::read(&memory_paths[0]).unwrap(), transaction);
    assert_file_bytes(
        &project.index_path(),
        &cache_before_recovery,
        "symbolic-switch recovery SQLite cache",
    );
    assert_eq!(fs::read(&journal_path).unwrap(), journal_before_recovery);
    assert_eq!(project.pending_journals(), vec![journal]);
}

#[test]
fn git_hooks_receive_canonical_order_arguments_and_may_rewrite_the_message() {
    let project = Project::new("git-hook-order-and-message");
    project.init();
    let head_before = project.head();
    project.install_hook(
        "pre-commit",
        "#!/bin/sh\ntest \"$#\" -eq 0 || exit 31\norder=$(git rev-parse --git-path rem-hook-order)\n: > \"$order\"\nprintf '%s\\n' 'pre-commit argc=0' >> \"$order\"\n",
    );
    project.install_hook(
        "prepare-commit-msg",
        "#!/bin/sh\ntest \"$#\" -eq 2 || exit 32\ntest \"$2\" = message || exit 33\ntest -f \"$1\" || exit 34\norder=$(git rev-parse --git-path rem-hook-order)\nprintf '%s\\n' 'prepare-commit-msg argc=2 source=message' >> \"$order\"\nsed '1s/^/hook-rewritten: /' \"$1\" > \"$1.rewritten\" || exit 35\nmv \"$1.rewritten\" \"$1\" || exit 36\n",
    );
    project.install_hook(
        "commit-msg",
        "#!/bin/sh\ntest \"$#\" -eq 1 || exit 37\ntest -f \"$1\" || exit 38\ngrep -q '^hook-rewritten:' \"$1\" || exit 39\ngrep -q '^Rem-Transaction: ' \"$1\" || exit 40\ngrep -q '^Rem-Device: ' \"$1\" || exit 41\norder=$(git rev-parse --git-path rem-hook-order)\nprintf '%s\\n' 'commit-msg argc=1' >> \"$order\"\n",
    );
    project.install_hook(
        "post-commit",
        "#!/bin/sh\ntest \"$#\" -eq 0 || exit 42\ngit show -s --format=%B HEAD | grep -q '^hook-rewritten:' || exit 43\ngit show -s --format=%B HEAD | grep -q '^Rem-Transaction: ' || exit 44\ngit show -s --format=%B HEAD | grep -q '^Rem-Device: ' || exit 45\norder=$(git rev-parse --git-path rem-hook-order)\nprintf '%s\\n' 'post-commit argc=0' >> \"$order\"\n",
    );

    let output = project.rem_ok(&[
        "add",
        "--short",
        "# Hook ordering\nmessage hooks retain transaction identity",
    ]);
    let id = added_id(&output);
    assert_ne!(project.head(), head_before);
    assert_eq!(
        fs::read_to_string(project.vault.join(".git/rem-hook-order")).unwrap(),
        "pre-commit argc=0\nprepare-commit-msg argc=2 source=message\ncommit-msg argc=1\npost-commit argc=0\n"
    );
    let message = commit_message(&project, "HEAD");
    assert!(
        message.starts_with(&format!("hook-rewritten: rem: add short memory {id}")),
        "prepare-commit-msg rewrite was not committed: {message}"
    );
    assert!(trailer_value(&message, "Rem-Transaction:").is_some());
    assert!(trailer_value(&message, "Rem-Device:").is_some());
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
    assert_eq!(project.git_ok(&["status", "--short"]), "");
}

#[test]
fn crash_after_owned_intent_then_external_write_preserves_exact_b_m_c() {
    let project = Project::new("owned-intent-external-write");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Owned intent baseline\nbaseline before durable intent",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let baseline_head = project.head();
    let baseline_reflog = project.git_ok(&["reflog", "--format=%H"]);
    let baseline_cache = fs::read(project.index_path()).unwrap();
    let external = b"external bytes after owned intent became durable\n";

    let crashed = project.rem_at_failpoint(
        "after-owned-intent-before-write",
        &[
            "update",
            &id,
            "# Durable desired post-image\ntransaction M survives without live publication",
        ],
    );
    assert_eq!(
        crashed.status.code(),
        Some(86),
        "unexpected owned-intent failpoint result: {}",
        output_text(&crashed)
    );
    assert_eq!(
        fs::read(&path).unwrap(),
        baseline,
        "desired bytes reached the live path before the failpoint"
    );
    let journal = project.pending_journal();
    let journal_value = parse_toml_bytes(&fs::read(journal.join("journal.toml")).unwrap());
    assert_eq!(toml_string(&journal_value, "phase"), Some("mutated"));
    assert_eq!(toml_string(&journal_value, "candidate_commit_id"), None);
    assert_eq!(toml_string(&journal_value, "commit_id"), None);

    fs::write(&path, external).unwrap();
    project.permit_recovery_after_observed_child_exit();
    let recovered = project.rem(&["recover"]);
    assert_recovery_conflict_failure(&recovered, &relative);
    assert_eq!(fs::read(&path).unwrap(), external);
    assert_eq!(project.head(), baseline_head);
    assert_eq!(project.git_ok(&["reflog", "--format=%H"]), baseline_reflog);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert_file_bytes(
        &project.index_path(),
        &baseline_cache,
        "owned-intent recovery SQLite cache",
    );

    let transaction = fs::read(
        project
            .artifact_for(&journal, &relative)
            .join("transaction"),
    )
    .expect("durable desired post-image is missing from recovery evidence");
    assert!(bytes_contain(
        &transaction,
        b"transaction M survives without live publication"
    ));
    assert_conflict_artifact(
        &project.artifact_for(&journal, &relative),
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert!(!git_log_all(&project).contains("transaction M survives without live publication"));
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn editor_same_path_write_before_owned_publish_preserves_external_and_desired_images() {
    let project = Project::new("before-owned-publish-external-write");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Publish race baseline\nbaseline before editor race",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let baseline_head = project.head();
    let baseline_reflog = project.git_ok(&["reflog", "--format=%H"]);
    let baseline_cache = fs::read(project.index_path()).unwrap();
    let external = b"external editor won the same-path publish race\n";
    let editor = project.root.join("same-path-publish-race-editor.sh");
    fs::write(
        &editor,
        format!(
            "#!/bin/sh\nprintf '\\ntransaction desired M from editor\\n' >> \"$1\"\nprintf '%s' 'external editor won the same-path publish race\n' > '{}'\n",
            path.display()
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&editor).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&editor, permissions).unwrap();

    let crashed = project.rem_with_env_at_failpoint(
        "before-owned-publish",
        &["edit", &id],
        "EDITOR",
        &editor,
    );
    assert_eq!(
        crashed.status.code(),
        Some(86),
        "unexpected before-owned-publish result: {}",
        output_text(&crashed)
    );
    assert_eq!(fs::read(&path).unwrap(), external);
    let journal = project.pending_journal();
    let journal_value = parse_toml_bytes(&fs::read(journal.join("journal.toml")).unwrap());
    assert_eq!(toml_string(&journal_value, "phase"), Some("mutated"));
    assert_eq!(toml_string(&journal_value, "candidate_commit_id"), None);

    project.permit_recovery_after_observed_child_exit();
    let recovered = project.rem(&["recover"]);
    assert_recovery_conflict_failure(&recovered, &relative);
    assert_eq!(fs::read(&path).unwrap(), external);
    assert_eq!(project.head(), baseline_head);
    assert_eq!(project.git_ok(&["reflog", "--format=%H"]), baseline_reflog);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert_file_bytes(
        &project.index_path(),
        &baseline_cache,
        "before-owned-publish recovery SQLite cache",
    );

    let artifact = project.artifact_for(&journal, &relative);
    let transaction = fs::read(artifact.join("transaction"))
        .expect("editor's desired post-image is missing from recovery evidence");
    assert!(bytes_contain(
        &transaction,
        b"transaction desired M from editor"
    ));
    assert_conflict_artifact(
        &artifact,
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert!(!git_log_all(&project).contains("transaction desired M from editor"));
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn external_write_after_dirty_resolution_is_not_absorbed_into_the_baseline() {
    let project = Project::new("dirty-resolution-baseline-race");
    project.init();
    let dirty_relative = "dirty-resolution-fixture.md";
    let dirty_baseline = b"tracked bytes before dirty resolution\n";
    fs::write(project.vault.join(dirty_relative), dirty_baseline).unwrap();
    project.git_ok(&["add", "--", dirty_relative]);
    project.git_ok(&[
        "-c",
        "user.name=dirty-fixture",
        "-c",
        "user.email=dirty-fixture@example.invalid",
        "commit",
        "-m",
        "add dirty-resolution fixture",
    ]);
    fs::write(
        project.vault.join(dirty_relative),
        b"dirty bytes explicitly selected for restoration\n",
    )
    .unwrap();
    let external_relative = "late-external-after-resolution.md";
    let external = b"external writer after dirty resolution\n";
    let callback = project.write_executable(
        "dirty-resolution-callback.sh",
        &format!(
            "#!/bin/sh\ntest \"$1\" = after-dirty-resolution-before-baseline || exit 51\nprintf '%s' 'external writer after dirty resolution\n' > '{}'\nprintf '%s' ran > '{}/.git/rem-dirty-resolution-hook'\n",
            project.vault.join(external_relative).display(),
            project.vault.display(),
        ),
    );
    let head_before = project.head();
    let reflog_before = project.git_ok(&["reflog", "--format=%H"]);
    let cache_before = fs::read(project.index_path()).unwrap();
    let restore_approval = format!("add:{}", project.vault.display());

    let output = project.rem_with_transaction_hook(
        &[
            "add",
            "--short",
            "--restore-external",
            "--approve-restore-external",
            &restore_approval,
            "# Baseline race\nlate bytes must remain external",
        ],
        "after-dirty-resolution-before-baseline",
        &callback,
    );
    assert!(!output.status.success(), "late baseline write was absorbed");
    let error = output_text(&output);
    assert!(
        error.contains("baseline")
            || error.contains("external")
            || error.contains("changed")
            || error.contains("refusing"),
        "unexpected baseline-race error: {error}"
    );
    assert!(
        project
            .vault
            .join(".git/rem-dirty-resolution-hook")
            .is_file(),
        "transaction hook did not run"
    );
    assert_eq!(
        fs::read(project.vault.join(dirty_relative)).unwrap(),
        dirty_baseline
    );
    assert_eq!(
        fs::read(project.vault.join(external_relative)).unwrap(),
        external
    );
    assert_eq!(project.head(), head_before);
    assert_eq!(project.git_ok(&["reflog", "--format=%H"]), reflog_before);
    assert_git_path_absent(&project, external_relative);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "dirty-resolution race SQLite cache",
    );
    assert!(memory_files(&project.vault).is_empty());
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
    assert_eq!(
        project.git_ok(&["status", "--short"]),
        format!("?? {external_relative}\n")
    );
}

#[test]
fn approved_untracked_restore_revalidates_before_removing_a_replacement() {
    let project = Project::new("external-restore-untracked-race");
    project.init();
    let relative = "restore-race-untracked.md";
    let path = project.vault.join(relative);
    fs::write(&path, b"approved untracked B\n").unwrap();
    let external = b"external untracked C after approval\n";
    let callback = project.write_executable(
        "external-restore-untracked-callback.sh",
        &format!(
            "#!/bin/sh\ntest \"$1\" = before-external-restore-entry || exit 55\nprintf '%s' 'external untracked C after approval\n' > '{}.replacement'\nmv '{}.replacement' '{}'\n",
            path.display(),
            path.display(),
            path.display(),
        ),
    );
    let head_before = project.head();
    let reflog_before = project.git_ok(&["reflog", "--format=%H"]);
    let cache_before = fs::read(project.index_path()).unwrap();
    let restore_approval = format!("add:{}", project.vault.display());

    let output = project.rem_with_transaction_hook(
        &[
            "add",
            "--short",
            "--restore-external",
            "--approve-restore-external",
            &restore_approval,
            "# Restore race\nnever delete unapproved replacement bytes",
        ],
        "before-external-restore-entry",
        &callback,
    );
    assert_external_restore_race_failure(&output, relative);
    assert_eq!(fs::read(&path).unwrap(), external);
    assert_eq!(project.head(), head_before);
    assert_eq!(project.git_ok(&["reflog", "--format=%H"]), reflog_before);
    assert_git_path_absent(&project, relative);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "untracked restore-race SQLite cache",
    );
    assert!(memory_files(&project.vault).is_empty());
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn approved_tracked_restore_revalidates_before_overwriting_a_replacement() {
    let project = Project::new("external-restore-tracked-race");
    project.init();
    let relative = "restore-race-tracked.md";
    let path = project.vault.join(relative);
    let tracked = b"tracked HEAD baseline A\n";
    fs::write(&path, tracked).unwrap();
    project.git_ok(&["add", "--", relative]);
    project.git_ok(&[
        "-c",
        "user.name=restore-fixture",
        "-c",
        "user.email=restore-fixture@example.invalid",
        "commit",
        "-m",
        "add tracked restore fixture",
    ]);
    fs::write(&path, b"approved tracked dirty B\n").unwrap();
    let external = b"external tracked C after approval\n";
    let callback = project.write_executable(
        "external-restore-tracked-callback.sh",
        &format!(
            "#!/bin/sh\ntest \"$1\" = before-external-restore-entry || exit 56\nprintf '%s' 'external tracked C after approval\n' > '{}.replacement'\nmv '{}.replacement' '{}'\n",
            path.display(),
            path.display(),
            path.display(),
        ),
    );
    let head_before = project.head();
    let reflog_before = project.git_ok(&["reflog", "--format=%H"]);
    let cache_before = fs::read(project.index_path()).unwrap();
    let index_tree_before = project.git_ok(&["write-tree"]);
    let restore_approval = format!("add:{}", project.vault.display());

    let output = project.rem_with_transaction_hook(
        &[
            "add",
            "--short",
            "--restore-external",
            "--approve-restore-external",
            &restore_approval,
            "# Restore tracked race\nnever overwrite unapproved replacement bytes",
        ],
        "before-external-restore-entry",
        &callback,
    );
    assert_external_restore_race_failure(&output, relative);
    assert_eq!(fs::read(&path).unwrap(), external);
    assert_eq!(project.head(), head_before);
    assert_eq!(project.git_ok(&["reflog", "--format=%H"]), reflog_before);
    assert_eq!(project.git_ok(&["write-tree"]), index_tree_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), tracked);
    assert_eq!(git_object(&project, &format!(":{relative}")), tracked);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "tracked restore-race SQLite cache",
    );
    assert!(memory_files(&project.vault).is_empty());
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn approved_staged_restore_never_overwrites_a_concurrent_raw_index_c() {
    let project = Project::new("external-restore-staged-index-race");
    project.init();
    let relative = "restore-race-staged-index.md";
    let path = project.vault.join(relative);
    let head_bytes = b"tracked HEAD bytes A\n";
    fs::write(&path, head_bytes).unwrap();
    project.git_ok(&["add", "--", relative]);
    project.git_ok(&[
        "-c",
        "user.name=restore-index-fixture",
        "-c",
        "user.email=restore-index-fixture@example.invalid",
        "commit",
        "-m",
        "add staged restore fixture",
    ]);
    let approved_staged = b"approved staged bytes B\n";
    fs::write(&path, approved_staged).unwrap();
    project.git_ok(&["add", "--", relative]);
    assert_eq!(
        git_object(&project, &format!(":{relative}")),
        approved_staged
    );

    let external = b"external staged bytes C during restore publication\n";
    let callback = project.write_executable(
        "external-restore-index-callback.sh",
        &format!(
            "#!/bin/sh\ntest \"$1\" = before-external-restore-index-publication || exit 60\nprintf '%s' 'external staged bytes C during restore publication\n' > '{}/.git/rem-external-restore-index-payload'\noid=$(git -C '{}' hash-object -w '{}/.git/rem-external-restore-index-payload') || exit 61\ngit -C '{}' update-index --cacheinfo 100755 \"$oid\" '{}' || exit 62\ngit -C '{}' update-index --skip-worktree -- '{}' || exit 63\ngit -C '{}' write-tree > '{}/.git/rem-external-restore-index-tree-C' || exit 64\ncp '{}/.git/index' '{}/.git/rem-external-restore-index-C' || exit 65\n",
            project.vault.display(),
            project.vault.display(),
            project.vault.display(),
            project.vault.display(),
            relative,
            project.vault.display(),
            relative,
            project.vault.display(),
            project.vault.display(),
            project.vault.display(),
            project.vault.display(),
        ),
    );
    let head_before = project.head();
    let reflog_before = project.git_ok(&["reflog", "--format=%H"]);
    let cache_before = fs::read(project.index_path()).unwrap();
    let restore_approval = format!("add:{}", project.vault.display());

    let output = project.rem_with_transaction_hook(
        &[
            "add",
            "--short",
            "--restore-external",
            "--approve-restore-external",
            &restore_approval,
            "# Restore index race\nnever overwrite external staged C",
        ],
        "before-external-restore-index-publication",
        &callback,
    );
    assert!(
        !output.status.success(),
        "concurrent raw index C was overwritten by approved restoration"
    );
    let error = output_text(&output);
    assert!(
        error.contains("Git index")
            && (error.contains("changed")
                || error.contains("divergence")
                || error.contains("preserved")
                || error.contains("refusing")),
        "unexpected external-restore index race error: {error}"
    );
    assert_eq!(
        fs::read(project.vault.join(".git/index")).unwrap(),
        fs::read(project.vault.join(".git/rem-external-restore-index-C")).unwrap(),
        "external-restore publication rewrote raw index C"
    );
    assert_eq!(project.head(), head_before);
    assert_eq!(project.git_ok(&["reflog", "--format=%H"]), reflog_before);
    assert_eq!(git_object(&project, &format!(":{relative}")), external);
    let staged_entry = project.git_ok(&["ls-files", "--stage", "-v", "--", relative]);
    assert!(
        staged_entry.starts_with("S 100755 "),
        "external mode/skip-worktree state was normalized: {staged_entry}"
    );
    assert_eq!(
        project.git_ok(&["write-tree"]).trim(),
        fs::read_to_string(project.vault.join(".git/rem-external-restore-index-tree-C"))
            .unwrap()
            .trim(),
        "external staged tree C changed"
    );
    assert_eq!(fs::read(&path).unwrap(), head_bytes);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "external-restore index-race SQLite cache",
    );
    assert!(memory_files(&project.vault).is_empty());
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn approved_untracked_directory_restore_never_recursively_deletes_a_replacement_tree() {
    let project = Project::new("external-restore-directory-race");
    project.init();
    let relative = "restore-race-directory";
    let path = project.vault.join(relative);
    fs::create_dir(&path).unwrap();
    let baseline_child = b"approved directory child B\n";
    fs::write(path.join("approved-child.bin"), baseline_child).unwrap();
    let replacement = project.root.join("replacement-directory-C");
    fs::create_dir(&replacement).unwrap();
    let external = b"external replacement directory child C\n";
    fs::write(replacement.join("external-child.bin"), external).unwrap();
    let preserved_baseline = project.root.join("approved-directory-B");
    let callback = project.write_executable(
        "external-restore-directory-callback.sh",
        &format!(
            "#!/bin/sh\ntest \"$1\" = before-external-restore-entry || exit 57\nmv '{}' '{}'\nmv '{}' '{}'\n",
            path.display(),
            preserved_baseline.display(),
            replacement.display(),
            path.display(),
        ),
    );
    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();
    let restore_approval = format!("add:{}", project.vault.display());

    let output = project.rem_with_transaction_hook(
        &[
            "add",
            "--short",
            "--restore-external",
            "--approve-restore-external",
            &restore_approval,
            "# Restore directory race\nnever recurse into replacement trees",
        ],
        "before-external-restore-entry",
        &callback,
    );
    assert_external_restore_race_failure(&output, relative);
    assert!(path.is_dir());
    assert_eq!(fs::read(path.join("external-child.bin")).unwrap(), external);
    assert_eq!(
        fs::read(preserved_baseline.join("approved-child.bin")).unwrap(),
        baseline_child
    );
    assert_eq!(project.head(), head_before);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "directory restore-race SQLite cache",
    );
    assert!(memory_files(&project.vault).is_empty());
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn owned_delete_replacement_at_final_namespace_move_is_preserved_as_b_m_c() {
    let project = Project::new("owned-delete-final-check-race");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Delete race baseline\nexternal replacement must survive",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let external = b"external replacement after delete final check\n";
    let callback = project.write_executable(
        "owned-delete-final-check-callback.sh",
        &format!(
            "#!/bin/sh\ntest \"$1\" = after-owned-delete-recheck-before-namespace-move || exit 52\nprintf '%s' 'external replacement after delete final check\n' > '{}.replacement'\nmv '{}.replacement' '{}'\nprintf '%s' ran > '{}/.git/rem-delete-final-check-hook'\n",
            path.display(),
            path.display(),
            path.display(),
            project.vault.display(),
        ),
    );
    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();

    let output = project.rem_with_transaction_hook(
        &["delete", "--hard", &id, "--approve-hard-delete", &id],
        "after-owned-delete-recheck-before-namespace-move",
        &callback,
    );
    assert_recovery_conflict_failure(&output, &relative);
    assert!(
        project
            .vault
            .join(".git/rem-delete-final-check-hook")
            .is_file()
    );
    assert_eq!(fs::read(&path).unwrap(), external);
    assert_eq!(project.head(), head_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "delete-final-check rollback SQLite cache",
    );
    let journal = project.pending_journal();
    assert_conflict_artifact(
        &project.artifact_for(&journal, &relative),
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Absent,
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn newer_replacement_at_final_rollback_namespace_move_is_not_overwritten() {
    let project = Project::new("rollback-classification-replacement");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Rollback classify baseline\nclassify then revalidate",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let superseded_external = b"external C before newer rollback replacement\n";
    let external = b"newer external D at final rollback namespace move\n";
    project.install_hook("pre-commit", "#!/bin/sh\nexit 1\n");
    let transaction_capture = project.vault.join(".git/rem-rollback-classified-M");
    let callback = project.write_executable(
        "rollback-classification-callback.sh",
        &format!(
            "#!/bin/sh\ntest \"$1\" = after-rollback-recheck-before-entry-namespace-move || exit 53\ncp '{}' '{}'\nprintf '%s' 'external C before newer rollback replacement\n' > '{}.replacement-C'\nmv '{}.replacement-C' '{}'\nprintf '%s' 'newer external D at final rollback namespace move\n' > '{}.replacement-D'\nmv '{}.replacement-D' '{}'\n",
            path.display(),
            transaction_capture.display(),
            path.display(),
            path.display(),
            path.display(),
            path.display(),
            path.display(),
            path.display(),
        ),
    );
    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();

    let output = project.rem_with_transaction_hook(
        &[
            "update",
            &id,
            "# Rollback classify transaction\ntransaction M before replacement",
        ],
        "after-rollback-recheck-before-entry-namespace-move",
        &callback,
    );
    assert_recovery_conflict_failure(&output, &relative);
    let transaction = fs::read(&transaction_capture).unwrap();
    assert!(bytes_contain(
        &transaction,
        b"transaction M before replacement"
    ));
    assert_eq!(fs::read(&path).unwrap(), external);
    assert!(!bytes_contain(
        &fs::read(&path).unwrap(),
        superseded_external
    ));
    assert_eq!(project.head(), head_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "rollback-classification SQLite cache",
    );
    let journal = project.pending_journal();
    assert_conflict_artifact(
        &project.artifact_for(&journal, &relative),
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn crash_after_quarantining_a_final_replacement_never_loses_external_c() {
    let project = Project::new("crash-after-namespace-quarantine");
    project.init();
    let external = b"external C moved to quarantine before crash\0\xff\n";
    project.install_hook("pre-commit", "#!/bin/sh\nexit 1\n");
    let target_marker = project.root.join("quarantine-crash-target");
    let callback = project.write_executable(
        "quarantine-crash-replacement.sh",
        &format!(
            "#!/bin/sh\ntest \"$1\" = after-rollback-recheck-before-entry-namespace-move || exit 59\ntarget=$(find '{}/memories/short' -type f -name '*.md' -print | head -n 1)\ntest -n \"$target\" || exit 60\nprintf '%s\\n' \"$target\" > '{}'\nprintf 'external C moved to quarantine before crash\\000\\377\\n' > \"$target.replacement\"\nmv \"$target.replacement\" \"$target\"\n",
            project.vault.display(),
            target_marker.display(),
        ),
    );
    let head_before = project.head();
    let raw_git_index_before = fs::read(project.vault.join(".git/index")).unwrap();
    let cache_before = fs::read(project.index_path()).unwrap();

    let crashed = project.rem_with_transaction_hook_at_failpoint(
        &[
            "add",
            "--short",
            "# Quarantine crash transaction\ntransaction M before external replacement",
        ],
        "after-rollback-recheck-before-entry-namespace-move",
        &callback,
        "after-namespace-quarantine-rename",
    );
    assert_eq!(
        crashed.status.code(),
        Some(86),
        "namespace quarantine failpoint did not crash: {}",
        output_text(&crashed)
    );
    let path = PathBuf::from(
        fs::read_to_string(&target_marker)
            .expect("rollback replacement hook did not record its target")
            .trim(),
    );
    let relative = path
        .strip_prefix(&project.vault)
        .expect("hook target escaped the vault")
        .to_string_lossy()
        .to_string();
    assert!(
        !path.exists(),
        "source name remained live after the quarantine-rename failpoint"
    );
    let journal = project.pending_journal();
    let namespace = journal.join("namespace");
    let quarantined_before_recovery = find_regular_file_with_bytes(&namespace, external)
        .expect("external C was lost between source rename and intent update");
    let quarantine_metadata = fs::metadata(&quarantined_before_recovery).unwrap();
    let transaction_path = find_regular_file_containing(
        &journal.join("post-image"),
        b"transaction M before external replacement",
    )
    .expect("transaction post-image was not durable before rollback");
    let transaction = fs::read(transaction_path).unwrap();
    assert!(
        fs::read_dir(&namespace).unwrap().any(|entry| entry
            .unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "toml")),
        "namespace mutation intent was not durable before the rename"
    );
    assert_eq!(project.head(), head_before);

    project.permit_recovery_after_observed_child_exit();
    let recovered = project.rem(&["recover"]);
    assert_recovery_conflict_failure(&recovered, &relative);
    assert!(!path.exists(), "rollback recreated a baseline-absent path");
    assert!(
        !quarantined_before_recovery.exists(),
        "recovery left transient quarantine evidence"
    );
    let retained = retained_entry_for_inode(
        &project,
        quarantine_metadata.dev(),
        quarantine_metadata.ino(),
    );
    assert_eq!(
        fs::read(&retained).unwrap(),
        external,
        "external C was not retained byte-exactly"
    );
    assert_retained_manifest_states(
        &retained,
        &relative,
        &transaction,
        external,
        quarantine_metadata.dev(),
        quarantine_metadata.ino(),
    );
    assert_eq!(project.head(), head_before);
    assert_git_path_absent(&project, &relative);
    assert_eq!(
        fs::read(project.vault.join(".git/index")).unwrap(),
        raw_git_index_before,
        "recovery rewrote the pre-transaction Git index"
    );
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "quarantine-crash recovery SQLite cache",
    );
    assert_conflict_artifact(
        &project.artifact_for(&journal, &relative),
        &relative,
        ExpectedState::Absent,
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: external,
            executable: false,
        },
    );
    assert_lock_released_but_journal_retained(&project, &journal);

    let artifact = project.artifact_for(&journal, &relative);
    let artifact_before_second_recovery = snapshot_regular_files(&artifact);
    let retained_metadata_before_second_recovery = fs::metadata(&retained).unwrap();
    let repeated_recovery = project.rem(&["recover"]);
    assert_recovery_conflict_failure(&repeated_recovery, &relative);
    assert_eq!(project.pending_journals(), vec![journal.clone()]);
    assert_eq!(
        snapshot_regular_files(&artifact),
        artifact_before_second_recovery,
        "a repeated recovery changed the durable absent/M/C artifact"
    );
    assert!(
        !path.exists(),
        "repeated recovery recreated baseline B=absent"
    );
    assert_eq!(fs::read(&retained).unwrap(), external);
    let retained_metadata_after_second_recovery = fs::metadata(&retained).unwrap();
    assert_eq!(
        (
            retained_metadata_after_second_recovery.dev(),
            retained_metadata_after_second_recovery.ino()
        ),
        (
            retained_metadata_before_second_recovery.dev(),
            retained_metadata_before_second_recovery.ino()
        ),
        "a repeated recovery replaced the permanently retained external inode"
    );
    assert_eq!(project.head(), head_before);
    assert_git_path_absent(&project, &relative);
    assert_eq!(
        fs::read(project.vault.join(".git/index")).unwrap(),
        raw_git_index_before,
        "repeated recovery rewrote the pre-transaction Git index"
    );
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "repeated quarantine-crash recovery SQLite cache",
    );
    assert_lock_released_but_journal_retained(&project, &journal);
    assert_retained_root_excluded(&project);
}

#[test]
fn parent_directory_symlink_swap_before_rollback_restore_never_escapes_vault() {
    let project = Project::new("rollback-parent-symlink-swap");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Parent swap baseline\nnever follow an exchanged parent",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let short_dir = project.vault.join("memories/short");
    let moved_short_dir = project.root.join("transaction-short-directory");
    let external_parent = project.root.join("external-symlink-parent");
    fs::create_dir(&external_parent).unwrap();
    let external_path = external_parent.join(format!("{id}.md"));
    let external = b"external file behind swapped parent symlink\n";
    fs::write(&external_path, external).unwrap();
    let outside_sentinel = external_parent.join("outside-sentinel.bin");
    let outside_sentinel_bytes = b"outside directory sentinel must remain exact\0\xff\n";
    fs::write(&outside_sentinel, outside_sentinel_bytes).unwrap();
    project.install_hook("pre-commit", "#!/bin/sh\nexit 1\n");
    let callback = project.write_executable(
        "rollback-parent-symlink-callback.sh",
        &format!(
            "#!/bin/sh\ntest \"$1\" = after-rollback-recheck-before-entry-namespace-move || exit 54\nmv '{}' '{}'\nln -s '{}' '{}'\nprintf '%s' ran > '{}/.git/rem-parent-swap-hook'\n",
            short_dir.display(),
            moved_short_dir.display(),
            external_parent.display(),
            short_dir.display(),
            project.vault.display(),
        ),
    );
    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();

    let output = project.rem_with_transaction_hook(
        &[
            "update",
            &id,
            "# Parent swap transaction\ntransaction bytes stay in moved directory",
        ],
        "after-rollback-recheck-before-entry-namespace-move",
        &callback,
    );
    assert_recovery_conflict_failure(&output, &relative);
    assert!(
        fs::symlink_metadata(&short_dir)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&short_dir).unwrap(), external_parent);
    assert_eq!(fs::read(&external_path).unwrap(), external);
    assert_eq!(fs::read(&outside_sentinel).unwrap(), outside_sentinel_bytes);
    let mut outside_entries = fs::read_dir(&external_parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    outside_entries.sort();
    let mut expected_outside_entries = vec![
        OsString::from(format!("{id}.md")),
        OsString::from("outside-sentinel.bin"),
    ];
    expected_outside_entries.sort();
    assert_eq!(
        outside_entries, expected_outside_entries,
        "rollback created, removed, or renamed an entry through the swapped parent symlink"
    );
    assert_eq!(fs::read(&path).unwrap(), external);
    let transaction = fs::read(moved_short_dir.join(format!("{id}.md"))).unwrap();
    assert!(bytes_contain(
        &transaction,
        b"transaction bytes stay in moved directory"
    ));
    assert_eq!(project.head(), head_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "parent-symlink rollback SQLite cache",
    );
    let journal = project.pending_journal();
    let artifact = project.artifact_for(&journal, &relative);
    let artifact_transaction = fs::read(artifact.join("transaction"))
        .expect("transaction M disappeared instead of being preserved as conflict evidence");
    assert_eq!(artifact_transaction, transaction);
    assert_conflict_artifact(
        &artifact,
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Other,
    );
    assert_eq!(fs::read(&external_path).unwrap(), external);
    assert_eq!(fs::read(&outside_sentinel).unwrap(), outside_sentinel_bytes);
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn crash_after_live_git_index_publish_recovers_durable_expected_tree_and_raw_baseline() {
    let project = Project::new("after-git-add-before-expected-tree");
    project.init();
    let external_relative = "preexisting-staged-external.md";
    let external = b"preexisting staged external bytes\n";
    fs::write(project.vault.join(external_relative), external).unwrap();
    project.git_ok(&["add", "--", external_relative]);
    let head_before = project.head();
    let status_before = project.git_ok(&["status", "--short"]);
    let cache_before = fs::read(project.index_path()).unwrap();
    let raw_index_path = project.vault.join(".git/index");
    let index_semantics_before = git_index_semantics(&project, &[external_relative]);

    let crashed = project.rem_at_failpoint(
        "after-git-add-before-expected-tree",
        &[
            "add",
            "--short",
            "--accept-external",
            "# Staging crash\nexpected tree must predate live publication",
        ],
    );
    assert_eq!(
        crashed.status.code(),
        Some(86),
        "staging failpoint did not crash: {}",
        output_text(&crashed)
    );
    let journal = project.pending_journal();
    let durable_raw_baseline = fs::read(journal.join("git-index.baseline"))
        .expect("journal omitted its exact raw Git index baseline");
    let durable_raw_transaction = fs::read(journal.join("git-index.expected"))
        .expect("journal omitted its exact raw Git index transaction image");
    let journal_value = parse_toml_bytes(&fs::read(journal.join("journal.toml")).unwrap());
    assert_eq!(
        journal_value
            .get("staging_started")
            .and_then(toml::Value::as_bool),
        Some(true)
    );
    let expected_tree = toml_string(&journal_value, "expected_tree")
        .expect("live index was published without a durable expected_tree");
    assert_eq!(
        fs::read(&raw_index_path).unwrap(),
        durable_raw_transaction,
        "live raw Git index was published before its M image became durable"
    );
    assert_ne!(durable_raw_transaction, durable_raw_baseline);
    assert_eq!(project.git_ok(&["write-tree"]).trim(), expected_tree);
    assert_eq!(project.head(), head_before);
    assert_eq!(
        git_object(&project, &format!(":{external_relative}")),
        external
    );
    assert!(
        !project
            .git(&["cat-file", "-e", &format!("HEAD:{external_relative}"),])
            .status
            .success(),
        "preexisting staged external path unexpectedly entered HEAD"
    );

    project.permit_recovery_after_observed_child_exit();
    let recovered = project.rem(&["recover"]);
    assert!(
        recovered.status.success(),
        "staging crash recovery failed: {}",
        output_text(&recovered)
    );
    assert!(output_text(&recovered).contains("rolled-back"));
    assert_eq!(project.head(), head_before);
    assert_eq!(project.git_ok(&["status", "--short"]), status_before);
    assert_eq!(fs::read(&raw_index_path).unwrap(), durable_raw_baseline);
    assert_eq!(
        git_index_semantics(&project, &[external_relative]),
        index_semantics_before
    );
    assert_eq!(
        fs::read(project.vault.join(external_relative)).unwrap(),
        external
    );
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "staging crash SQLite cache",
    );
    assert!(memory_files(&project.vault).is_empty());
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
}

#[test]
fn orphan_expected_index_before_journal_binding_recovers_every_baseline_plane() {
    let project = Project::new("orphan-expected-index-safe-recovery");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Orphan expected baseline\nall planes return here after recovery",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    for (flag_path, bytes) in [
        ("orphan-skip-worktree.md", b"skip-worktree B\n".as_slice()),
        (
            "orphan-assume-unchanged.md",
            b"assume-unchanged B\n".as_slice(),
        ),
    ] {
        fs::write(project.vault.join(flag_path), bytes).unwrap();
        project.git_ok(&["add", "--", flag_path]);
    }
    project.git_ok(&[
        "-c",
        "user.name=orphan-index-fixture",
        "-c",
        "user.email=orphan-index-fixture@example.invalid",
        "commit",
        "-m",
        "add orphan index flag fixtures",
    ]);
    project.git_ok(&[
        "update-index",
        "--skip-worktree",
        "--",
        "orphan-skip-worktree.md",
    ]);
    project.git_ok(&[
        "update-index",
        "--assume-unchanged",
        "--",
        "orphan-assume-unchanged.md",
    ]);
    let flag_semantics_before = git_index_semantics(
        &project,
        &["orphan-skip-worktree.md", "orphan-assume-unchanged.md"],
    );
    let head_before = project.head();
    let reflog_before = project.git_ok(&["reflog", "--format=%H"]);
    let cache_before = fs::read(project.index_path()).unwrap();
    let raw_index_path = project.vault.join(".git/index");

    let crashed = project.rem_at_failpoint(
        "after-expected-index-durable-before-journal",
        &[
            "update",
            &id,
            "# Orphan expected transaction\nprivate staging evidence is not journal-bound",
        ],
    );
    assert_eq!(
        crashed.status.code(),
        Some(86),
        "orphan-expected failpoint did not crash: {}",
        output_text(&crashed)
    );
    let transaction = fs::read(&path).unwrap();
    assert!(bytes_contain(
        &transaction,
        b"private staging evidence is not journal-bound"
    ));
    assert_eq!(project.head(), head_before);
    assert_ne!(fs::read(project.index_path()).unwrap(), cache_before);
    let journal = project.pending_journal();
    let durable_raw_baseline = fs::read(journal.join("git-index.baseline"))
        .expect("journal omitted its exact raw Git index baseline");
    assert_eq!(fs::read(&raw_index_path).unwrap(), durable_raw_baseline);
    let journal_value = parse_toml_bytes(&fs::read(journal.join("journal.toml")).unwrap());
    assert_eq!(
        journal_value
            .get("staging_started")
            .and_then(toml::Value::as_bool),
        Some(false)
    );
    assert_eq!(toml_string(&journal_value, "expected_tree"), None);
    let expected_path = journal.join("git-index.expected");
    let orphan_expected = fs::read(&expected_path)
        .expect("failpoint did not leave durable orphan expected-index evidence");
    assert_ne!(orphan_expected, durable_raw_baseline);

    project.permit_recovery_after_observed_child_exit();
    let recovery = project.rem(&["recover"]);
    assert!(
        recovery.status.success(),
        "safe orphan expected-index recovery failed: {}",
        output_text(&recovery)
    );
    assert!(output_text(&recovery).contains("rolled-back"));
    assert_eq!(fs::read(&path).unwrap(), baseline);
    assert_eq!(fs::read(&raw_index_path).unwrap(), durable_raw_baseline);
    assert_eq!(
        git_index_semantics(
            &project,
            &["orphan-skip-worktree.md", "orphan-assume-unchanged.md"],
        ),
        flag_semantics_before,
        "orphan recovery normalized baseline Git index flags"
    );
    assert_eq!(project.head(), head_before);
    assert_eq!(project.git_ok(&["reflog", "--format=%H"]), reflog_before);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "orphan-expected recovery SQLite cache",
    );
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
    assert_eq!(project.git_ok(&["status", "--short"]), "");
}

#[test]
fn changed_live_or_orphan_expected_index_evidence_is_fail_closed_and_retained() {
    for variant in ["live-raw-index", "orphan-expected-file"] {
        let project = Project::new(variant);
        project.init();
        let id = added_id(&project.rem_ok(&[
            "add",
            "--short",
            "# Orphan evidence baseline\ntamper recovery must retain exact state",
        ]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let head_before = project.head();
        let raw_index_path = project.vault.join(".git/index");
        let raw_index_before = fs::read(&raw_index_path).unwrap();
        let crashed = project.rem_at_failpoint(
            "after-expected-index-durable-before-journal",
            &[
                "update",
                &id,
                "# Orphan evidence transaction\nretain this M while evidence is untrusted",
            ],
        );
        assert_eq!(crashed.status.code(), Some(86), "{}", output_text(&crashed));
        let transaction = fs::read(&path).unwrap();
        let cache_before_recovery = fs::read(project.index_path()).unwrap();
        let journal = project.pending_journal();
        let journal_path = journal.join("journal.toml");
        let journal_before_recovery = fs::read(&journal_path).unwrap();
        let expected_path = journal.join("git-index.expected");
        let orphan_expected = fs::read(&expected_path).unwrap();
        let external_index_relative = "external-index-C-after-orphan.md";
        let external_index = b"external staged C after orphan expected evidence\n";

        let (raw_live_before_recovery, expected_before_recovery) = match variant {
            "live-raw-index" => {
                let payload = project.vault.join(".git/rem-orphan-external-index-payload");
                fs::write(&payload, external_index).unwrap();
                let oid = project
                    .git_ok(&["hash-object", "-w", payload.to_str().unwrap()])
                    .trim()
                    .to_owned();
                project.git_ok(&[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    "100644",
                    &oid,
                    external_index_relative,
                ]);
                let raw_external = fs::read(&raw_index_path).unwrap();
                assert_ne!(raw_external, raw_index_before);
                assert_ne!(raw_external, orphan_expected);
                (raw_external, orphan_expected)
            }
            "orphan-expected-file" => {
                let mut tampered = orphan_expected;
                tampered.extend_from_slice(b"tampered orphan expected evidence");
                fs::write(&expected_path, &tampered).unwrap();
                (raw_index_before.clone(), tampered)
            }
            _ => unreachable!(),
        };

        project.permit_recovery_after_observed_child_exit();
        let recovery = project.rem(&["recover"]);
        assert!(
            !recovery.status.success(),
            "changed {variant} evidence was accepted"
        );
        let error = output_text(&recovery);
        assert!(
            error.contains("Git index")
                && (error.contains("expected")
                    || error.contains("orphan")
                    || error.contains("changed")
                    || error.contains("does not match")),
            "unexpected {variant} rejection: {error}"
        );
        assert_eq!(fs::read(&raw_index_path).unwrap(), raw_live_before_recovery);
        assert_eq!(fs::read(&expected_path).unwrap(), expected_before_recovery);
        assert_eq!(fs::read(&path).unwrap(), transaction);
        assert_ne!(transaction, baseline);
        assert_eq!(project.head(), head_before);
        assert_file_bytes(
            &project.index_path(),
            &cache_before_recovery,
            &format!("{variant} fail-closed SQLite cache"),
        );
        assert_eq!(fs::read(&journal_path).unwrap(), journal_before_recovery);
        if variant == "live-raw-index" {
            assert_eq!(
                git_object(&project, &format!(":{external_index_relative}")),
                external_index
            );
            assert!(!project.vault.join(external_index_relative).exists());
        }
        project.assert_no_recovery_conflicts();
        assert_lock_released_but_journal_retained(&project, &journal);
    }
}

#[test]
fn external_raw_index_after_staging_crash_is_preserved_with_its_journal() {
    let project = Project::new("staging-crash-external-raw-index");
    project.init();
    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();
    let crashed = project.rem_at_failpoint(
        "after-git-add-before-expected-tree",
        &[
            "add",
            "--short",
            "# Staging crash divergence\nraw external C must remain exact",
        ],
    );
    assert_eq!(crashed.status.code(), Some(86), "{}", output_text(&crashed));
    let journal = project.pending_journal();
    let journal_path = journal.join("journal.toml");
    let journal_before_recovery = fs::read(&journal_path).unwrap();
    let value = parse_toml_bytes(&journal_before_recovery);
    assert!(toml_string(&value, "expected_tree").is_some());
    let raw_baseline = fs::read(journal.join("git-index.baseline")).unwrap();
    let raw_transaction = fs::read(journal.join("git-index.expected")).unwrap();
    let external_relative = "external-index-only-after-crash.md";
    let payload_path = project.vault.join(".git/rem-external-index-payload");
    let external = b"external index-only bytes after staging crash\n";
    fs::write(&payload_path, external).unwrap();
    let oid = project
        .git_ok(&["hash-object", "-w", payload_path.to_str().unwrap()])
        .trim()
        .to_owned();
    project.git_ok(&[
        "update-index",
        "--add",
        "--cacheinfo",
        "100644",
        &oid,
        external_relative,
    ]);
    assert!(!project.vault.join(external_relative).exists());
    assert_eq!(
        git_object(&project, &format!(":{external_relative}")),
        external
    );
    let raw_index_path = project.vault.join(".git/index");
    let raw_external = fs::read(&raw_index_path).unwrap();
    assert_ne!(raw_external, raw_baseline);
    assert_ne!(raw_external, raw_transaction);

    project.permit_recovery_after_observed_child_exit();
    let recovery = project.rem(&["recover"]);
    assert!(
        !recovery.status.success(),
        "divergent raw index was overwritten"
    );
    let error = output_text(&recovery);
    assert!(
        error.contains("Git index")
            && (error.contains("divergence")
                || error.contains("preserved")
                || error.contains("retained")),
        "unexpected raw-index recovery error: {error}"
    );
    assert_eq!(project.head(), head_before);
    assert_eq!(fs::read(&raw_index_path).unwrap(), raw_external);
    assert_eq!(
        git_object(&project, &format!(":{external_relative}")),
        external
    );
    assert!(!project.vault.join(external_relative).exists());
    assert!(memory_files(&project.vault).is_empty());
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "divergent raw-index recovery SQLite cache",
    );
    assert_eq!(fs::read(&journal_path).unwrap(), journal_before_recovery);
    project.assert_no_recovery_conflicts();
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn editor_temporary_replacement_and_vault_side_effect_are_both_preserved() {
    let project = Project::new("editor-temp-replacement");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Editor temp baseline\nprivate temporary identity matters",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let external_vault = b"external vault bytes from editor replacement\n";
    let external_temp = b"external replacement at editor temporary path\n";
    let temp_marker = project.root.join("editor-temp-path");
    let editor = project.write_executable(
        "editor-temp-replacement.sh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$1\" > '{}'\nprintf '\\neditor desired bytes before cleanup race\\n' >> \"$1\"\n",
            temp_marker.display(),
        ),
    );
    let callback = project.write_executable(
        "editor-temp-cleanup-callback.sh",
        &format!(
            "#!/bin/sh\ntest \"$1\" = before-editor-temp-cleanup || exit 58\ntemporary=$(cat '{}')\nmv \"$temporary\" \"$temporary.editor-original\"\nprintf '%s' 'external replacement at editor temporary path\n' > \"$temporary\"\nprintf '%s' 'external vault bytes from editor replacement\n' > '{}'\n",
            temp_marker.display(),
            path.display(),
        ),
    );
    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();

    let output = project.rem_with_editor_and_transaction_hook(
        &["edit", &id],
        &editor,
        "before-editor-temp-cleanup",
        &callback,
    );
    assert!(
        !output.status.success(),
        "editor temp replacement was accepted"
    );
    let error = output_text(&output);
    let temp = PathBuf::from(
        fs::read_to_string(&temp_marker)
            .expect("editor did not record its private temporary path")
            .trim(),
    );
    assert!(
        !temp.starts_with(&project.vault),
        "editor temporary remained inside the vault: {}",
        temp.display()
    );
    assert!(
        error.contains("editor") && error.contains(&temp.to_string_lossy().to_string()),
        "error omitted preserved editor replacement path: {error}"
    );
    assert_eq!(fs::read(&temp).unwrap(), external_temp);
    let editor_original = fs::read(temp.with_file_name(format!(
        "{}.editor-original",
        temp.file_name().unwrap().to_string_lossy()
    )))
    .unwrap();
    assert!(bytes_contain(
        &editor_original,
        b"editor desired bytes before cleanup race"
    ));
    assert_eq!(fs::read(&path).unwrap(), external_vault);
    assert_eq!(project.head(), head_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "editor-temp rollback SQLite cache",
    );
    let journal = project.pending_journal();
    assert_conflict_artifact(
        &project.artifact_for(&journal, &relative),
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: external_vault,
            executable: false,
        },
    );
    assert_eq!(fs::read(&temp).unwrap(), external_temp);
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn editor_tmpdir_anywhere_inside_vault_is_rejected_before_creating_scratch_data() {
    let project = Project::new("editor-tmpdir-inside-vault");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# TMPDIR baseline\neditor scratch must stay outside the vault",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();
    let vault_tmp = project.vault.join("tmp");
    fs::create_dir(&vault_tmp).unwrap();
    let editor_marker = project.root.join("inside-vault-editor-ran");
    let editor = project.write_executable(
        "must-not-run-editor.sh",
        &format!(
            "#!/bin/sh\nprintf '%s' ran > '{}'\nprintf '%s' hostile > \"$1\"\n",
            editor_marker.display()
        ),
    );

    let output =
        project.rem_with_two_paths(&["edit", &id], ("EDITOR", &editor), ("TMPDIR", &vault_tmp));
    assert!(
        !output.status.success(),
        "vault-internal TMPDIR was accepted"
    );
    let error = output_text(&output);
    assert!(
        error.contains("temporary directory")
            && error.contains("inside the vault")
            && error.contains("refusing"),
        "unexpected TMPDIR rejection: {error}"
    );
    assert!(!editor_marker.exists(), "editor ran with an unsafe TMPDIR");
    assert_eq!(fs::read(&path).unwrap(), baseline);
    assert_eq!(project.head(), head_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "vault-TMPDIR rejection SQLite cache",
    );
    assert!(fs::read_dir(&vault_tmp).unwrap().next().is_none());
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
    assert_eq!(project.git_ok(&["status", "--short"]), "");
}

#[test]
fn editor_tmpdir_symlink_alias_into_vault_is_rejected_before_editor_runs() {
    let project = Project::new("editor-tmpdir-symlink-alias");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# TMPDIR alias baseline\ncanonical containment must be enforced",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();
    let vault_tmp = project.vault.join("aliased-tmp-target");
    fs::create_dir(&vault_tmp).unwrap();
    let outside_alias = project.root.join("apparently-outside-tmp");
    symlink(&vault_tmp, &outside_alias).unwrap();
    let editor_marker = project.root.join("symlink-alias-editor-ran");
    let editor = project.write_executable(
        "must-not-run-through-tmpdir-alias.sh",
        &format!(
            "#!/bin/sh\nprintf '%s' ran > '{}'\nprintf '%s' hostile > \"$1\"\n",
            editor_marker.display()
        ),
    );

    let output = project.rem_with_two_paths(
        &["edit", &id],
        ("EDITOR", &editor),
        ("TMPDIR", &outside_alias),
    );
    assert!(
        !output.status.success(),
        "TMPDIR symlink alias into the vault was accepted"
    );
    let error = output_text(&output);
    assert!(
        error.contains("temporary directory")
            && error.contains("inside the vault")
            && error.contains("refusing"),
        "unexpected TMPDIR alias rejection: {error}"
    );
    assert!(
        !editor_marker.exists(),
        "editor ran through unsafe TMPDIR alias"
    );
    assert!(fs::read_dir(&vault_tmp).unwrap().next().is_none());
    assert_eq!(fs::read(&path).unwrap(), baseline);
    assert_eq!(project.head(), head_before);
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
    assert_eq!(git_object(&project, &format!(":{relative}")), baseline);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "TMPDIR symlink-alias SQLite cache",
    );
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
    assert_eq!(project.git_ok(&["status", "--short"]), "");
}

#[test]
fn crash_after_mutation_or_index_then_external_write_never_overwrites_either_stream() {
    for failpoint in ["after-mutation", "after-index"] {
        let project = Project::new(failpoint);
        project.init();
        let id =
            added_id(&project.rem_ok(&["add", "--short", "# Crash baseline\nstable before crash"]));
        let relative = format!("memories/short/{id}.md");
        let path = project.vault.join(&relative);
        let baseline = fs::read(&path).unwrap();
        let head_before = project.head();
        let index_before = fs::read(project.index_path()).unwrap();
        let transaction_token = format!("transaction-crash-{failpoint}");
        let crashed = project.rem_at_failpoint(
            failpoint,
            &[
                "update",
                &id,
                &format!("# Interrupted\n{transaction_token}"),
            ],
        );
        assert_eq!(crashed.status.code(), Some(86));
        let transaction = fs::read(&path).unwrap();
        assert!(bytes_contain(&transaction, transaction_token.as_bytes()));
        let external = format!("external writer after {failpoint}\n").into_bytes();
        fs::write(&path, &external).unwrap();

        project.permit_recovery_after_observed_child_exit();
        let recovered = project.rem(&["recover"]);
        assert_recovery_conflict_failure(&recovered, &relative);
        assert_eq!(fs::read(&path).unwrap(), external);
        assert_file_bytes(&project.index_path(), &index_before, "SQLite recovery");
        project.assert_head_and_git_index(&head_before);
        assert_eq!(git_object(&project, &format!("HEAD:{relative}")), baseline);
        assert_eq!(git_object(&project, &format!(":{relative}")), baseline);

        let journal = project.pending_journal();
        assert_conflict_artifact(
            &project.artifact_for(&journal, &relative),
            &relative,
            ExpectedState::Regular {
                bytes: &baseline,
                executable: false,
            },
            ExpectedState::Regular {
                bytes: &transaction,
                executable: false,
            },
            ExpectedState::Regular {
                bytes: &external,
                executable: false,
            },
        );
        assert_lock_released_but_journal_retained(&project, &journal);
    }
}

#[test]
fn binary_executable_external_divergence_is_byte_exact_and_not_normalized() {
    let project = Project::new("binary-executable");
    project.init();
    let id =
        added_id(&project.rem_ok(&["add", "--short", "# Binary baseline\ntext before binary"]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    let crashed = project.rem_at_failpoint(
        "after-index",
        &["update", &id, "# Binary transaction\nnever conflate bytes"],
    );
    assert_eq!(crashed.status.code(), Some(86));
    let transaction = fs::read(&path).unwrap();
    let external = b"\0\xff\x80external\r\nbinary\0bytes\n";
    fs::write(&path, external).unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).unwrap();

    project.permit_recovery_after_observed_child_exit();
    let recovered = project.rem(&["recover"]);
    assert_recovery_conflict_failure(&recovered, &relative);
    assert_eq!(fs::read(&path).unwrap(), external);
    assert!(fs::metadata(&path).unwrap().permissions().mode() & 0o111 != 0);
    assert_file_bytes(&project.index_path(), &index_before, "SQLite recovery");
    project.assert_head_and_git_index(&head_before);

    let journal = project.pending_journal();
    assert_conflict_artifact(
        &project.artifact_for(&journal, &relative),
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: external,
            executable: true,
        },
    );
}

#[test]
fn regular_file_to_symlink_flip_preserves_link_target_bytes_without_following_it() {
    let project = Project::new("symlink-flip");
    project.init();
    let id = added_id(&project.rem_ok(&["add", "--short", "# Link baseline\nregular baseline"]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    let crashed = project.rem_at_failpoint(
        "after-mutation",
        &["update", &id, "# Link transaction\nregular transaction"],
    );
    assert_eq!(crashed.status.code(), Some(86));
    let transaction = fs::read(&path).unwrap();
    #[cfg(target_os = "linux")]
    let outside_name = OsString::from_vec(b"outside-symlink-target-\xff".to_vec());
    #[cfg(not(target_os = "linux"))]
    let outside_name = OsString::from("outside-symlink-target");
    let outside = project.root.join(&outside_name);
    let outside_bytes = b"outside target must never be read or overwritten\n";
    fs::write(&outside, outside_bytes).unwrap();
    fs::remove_file(&path).unwrap();
    let mut target_bytes = b"../../../".to_vec();
    target_bytes.extend_from_slice(outside_name.as_bytes());
    let target = OsString::from_vec(target_bytes);
    symlink(&target, &path).unwrap();

    project.permit_recovery_after_observed_child_exit();
    let recovered = project.rem(&["recover"]);
    assert_recovery_conflict_failure(&recovered, &relative);
    assert!(
        fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_link(&path).unwrap().as_os_str(),
        target.as_os_str()
    );
    assert_eq!(fs::read(&outside).unwrap(), outside_bytes);
    assert_file_bytes(&project.index_path(), &index_before, "SQLite recovery");
    project.assert_head_and_git_index(&head_before);

    let journal = project.pending_journal();
    assert_conflict_artifact(
        &project.artifact_for(&journal, &relative),
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Symlink(target.as_bytes()),
    );
}

#[test]
fn regular_file_to_directory_flip_never_deletes_or_traverses_external_children() {
    let project = Project::new("directory-flip");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Directory baseline\nregular file before type flip",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline = fs::read(&path).unwrap();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    let crashed = project.rem_at_failpoint(
        "after-index",
        &[
            "update",
            &id,
            "# Directory transaction\nregular transaction state",
        ],
    );
    assert_eq!(crashed.status.code(), Some(86));
    let transaction = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let child = path.join("external-child.bin");
    let child_bytes = b"\0external directory child\xff\n";
    fs::write(&child, child_bytes).unwrap();

    project.permit_recovery_after_observed_child_exit();
    let recovered = project.rem(&["recover"]);
    assert_recovery_conflict_failure(&recovered, &relative);
    assert!(fs::symlink_metadata(&path).unwrap().is_dir());
    assert_eq!(fs::read(&child).unwrap(), child_bytes);
    assert_file_bytes(&project.index_path(), &index_before, "SQLite recovery");
    project.assert_head_and_git_index(&head_before);

    let journal = project.pending_journal();
    assert_conflict_artifact(
        &project.artifact_for(&journal, &relative),
        &relative,
        ExpectedState::Regular {
            bytes: &baseline,
            executable: false,
        },
        ExpectedState::Regular {
            bytes: &transaction,
            executable: false,
        },
        ExpectedState::Directory,
    );
    assert_eq!(fs::read(&child).unwrap(), child_bytes);
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn path_traversal_in_tampered_journal_is_rejected_without_touching_outside_file() {
    let project = Project::new("journal-traversal");
    project.init();
    let id =
        added_id(&project.rem_ok(&["add", "--short", "# Traversal baseline\nprotect outside"]));
    let relative = format!("memories/short/{id}.md");
    let crashed = project.rem_at_failpoint(
        "after-mutation",
        &["update", &id, "# Traversal transaction\nnever escape root"],
    );
    assert_eq!(crashed.status.code(), Some(86));
    let journal = project.pending_journal();
    let journal_path = journal.join("journal.toml");
    let raw = fs::read_to_string(&journal_path).unwrap();
    assert!(
        raw.contains(&relative),
        "write-set path missing from journal"
    );
    let tampered = raw.replacen(&relative, "../outside-guard", 1);
    assert_ne!(tampered, raw);
    fs::write(&journal_path, tampered).unwrap();
    let outside = project.root.join("outside-guard");
    let guard = b"outside sentinel remains exact\n";
    fs::write(&outside, guard).unwrap();

    project.permit_recovery_after_observed_child_exit();
    let recovered = project.rem(&["recover"]);
    assert!(!recovered.status.success(), "tampered journal was accepted");
    assert_eq!(fs::read(&outside).unwrap(), guard);
    assert!(journal.join("journal.toml").is_file());
    assert_eq!(project.pending_journals(), vec![journal]);
}

#[test]
fn tampered_conflict_payload_and_manifest_are_fail_closed_and_never_follow_symlinks() {
    assert_tampered_payload_symlink_is_rejected();
    assert_tampered_manifest_is_rejected();
}

#[test]
fn valid_but_wrong_expected_tree_oid_never_authorizes_candidate_rollback() {
    let project = Project::new("wrong-expected-tree-oid");
    project.init();
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Tree tamper baseline\nbaseline tree must remain distinct",
    ]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let baseline_head = project.head();
    let baseline_tree = commit_tree(&project, &baseline_head);
    let crashed = project.rem_at_failpoint(
        "after-candidate-ref-update",
        &[
            "update",
            &id,
            "# Tree tamper transaction\nwrong tree must not authorize rollback",
        ],
    );
    assert_eq!(crashed.status.code(), Some(86), "{}", output_text(&crashed));
    let candidate = project.head();
    assert_ne!(candidate, baseline_head);
    let candidate_tree = commit_tree(&project, &candidate);
    assert_ne!(candidate_tree, baseline_tree);
    let transaction = fs::read(&path).unwrap();
    let git_index_tree = project.git_ok(&["write-tree"]);
    let status_before = project.git_ok(&["status", "--short"]);
    let cache_before = fs::read(project.index_path()).unwrap();

    let journal = project.pending_journal();
    let journal_path = journal.join("journal.toml");
    let mut value = parse_toml_bytes(&fs::read(&journal_path).unwrap());
    assert_eq!(
        toml_string(&value, "candidate_commit_id"),
        Some(candidate.as_str())
    );
    assert_eq!(
        toml_string(&value, "expected_tree"),
        Some(candidate_tree.as_str())
    );
    value["expected_tree"] = toml::Value::String(baseline_tree);
    let tampered = toml::to_string_pretty(&value).unwrap().into_bytes();
    fs::write(&journal_path, &tampered).unwrap();
    project.permit_recovery_after_observed_child_exit();

    let recovery = project.rem(&["recover"]);
    assert!(
        !recovery.status.success(),
        "wrong-tree journal was accepted"
    );
    let error = output_text(&recovery);
    assert!(
        error.contains("tree") || error.contains("exact") || error.contains("refusing"),
        "unexpected wrong-tree rejection: {error}"
    );
    assert_eq!(project.head(), candidate, "tampered journal reset HEAD");
    assert_eq!(project.git_ok(&["write-tree"]), git_index_tree);
    assert_eq!(project.git_ok(&["status", "--short"]), status_before);
    assert_eq!(fs::read(&path).unwrap(), transaction);
    assert_file_bytes(
        &project.index_path(),
        &cache_before,
        "wrong-tree recovery SQLite cache",
    );
    assert_eq!(fs::read(&journal_path).unwrap(), tampered);
    assert_eq!(commit_device_rows(&project, &candidate), 0);
    project.assert_no_recovery_conflicts();
    assert_lock_released_but_journal_retained(&project, &journal);
}

#[test]
fn happy_path_commits_and_reindexes_without_recovery_artifacts() {
    let project = Project::new("happy-path");
    project.init();
    let initial_head = project.head();
    let added = project.rem_ok(&["add", "--short", "# Happy path\nhappy-path-initial"]);
    let id = added_id(&added);
    let after_add = project.head();
    assert_ne!(after_add, initial_head);
    let updated = project.rem_ok(&[
        "update",
        &id,
        "# Happy path updated\nhappy-path-search-regression",
    ]);
    assert!(updated.contains(&id));
    assert_ne!(project.head(), after_add);
    let relative = format!("memories/short/{id}.md");
    let worktree = fs::read(project.vault.join(&relative)).unwrap();
    assert_eq!(git_object(&project, &format!("HEAD:{relative}")), worktree);
    assert_eq!(git_object(&project, &format!(":{relative}")), worktree);
    let search = project.rem_ok(&["search", "happy-path-search-regression"]);
    assert!(search.contains(&id), "{search}");
    project.assert_no_transaction_residue();
    project.assert_no_recovery_conflicts();
    assert_eq!(project.git_ok(&["status", "--short"]), "");
}

fn assert_tampered_payload_symlink_is_rejected() {
    let project = Project::new("tampered-payload");
    project.init();
    let id = added_id(&project.rem_ok(&["add", "--short", "# Artifact baseline\noriginal"]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let crashed = project.rem_at_failpoint(
        "after-mutation",
        &["update", &id, "# Artifact transaction\ntransaction"],
    );
    assert_eq!(crashed.status.code(), Some(86));
    fs::write(&path, b"external artifact source\n").unwrap();
    project.permit_recovery_after_observed_child_exit();
    let first = project.rem(&["recover"]);
    assert_recovery_conflict_failure(&first, &relative);
    let journal = project.pending_journal();
    let artifact = project.artifact_for(&journal, &relative);
    let payload = artifact.join("external");
    let outside = project.root.join("artifact-outside-guard");
    let guard = b"artifact symlink guard\n";
    fs::write(&outside, guard).unwrap();
    fs::remove_file(&payload).unwrap();
    symlink(&outside, &payload).unwrap();

    let second = project.rem(&["recover"]);
    assert_artifact_tamper_failure(&second, "symlink payload");
    assert_eq!(fs::read(&outside).unwrap(), guard);
    assert!(
        fs::symlink_metadata(&payload)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(project.pending_journals(), vec![journal]);
}

fn assert_tampered_manifest_is_rejected() {
    let project = Project::new("tampered-manifest");
    project.init();
    let id = added_id(&project.rem_ok(&["add", "--short", "# Manifest baseline\noriginal"]));
    let relative = format!("memories/short/{id}.md");
    let path = project.vault.join(&relative);
    let crashed = project.rem_at_failpoint(
        "after-index",
        &["update", &id, "# Manifest transaction\ntransaction"],
    );
    assert_eq!(crashed.status.code(), Some(86));
    fs::write(&path, b"manifest external source\n").unwrap();
    project.permit_recovery_after_observed_child_exit();
    let first = project.rem(&["recover"]);
    assert_recovery_conflict_failure(&first, &relative);
    let journal = project.pending_journal();
    let artifact = project.artifact_for(&journal, &relative);
    let manifest_path = artifact.join("manifest.toml");
    let raw = fs::read_to_string(&manifest_path).unwrap();
    let tampered = raw.replacen(&relative, "../manifest-escape", 1);
    assert_ne!(tampered, raw);
    fs::write(&manifest_path, tampered).unwrap();

    let second = project.rem(&["recover"]);
    assert_artifact_tamper_failure(&second, "manifest path");
    assert_eq!(fs::read(&path).unwrap(), b"manifest external source\n");
    assert_eq!(project.pending_journals(), vec![journal]);
}

fn assert_conflict_artifact(
    artifact: &Path,
    relative: &str,
    baseline: ExpectedState<'_>,
    transaction: ExpectedState<'_>,
    external: ExpectedState<'_>,
) {
    let metadata = fs::symlink_metadata(artifact)
        .unwrap_or_else(|err| panic!("missing artifact {}: {err}", artifact.display()));
    assert!(metadata.is_dir() && !metadata.file_type().is_symlink());
    let manifest_path = artifact.join("manifest.toml");
    let manifest_metadata = fs::symlink_metadata(&manifest_path).unwrap();
    assert!(manifest_metadata.is_file() && !manifest_metadata.file_type().is_symlink());
    let raw = fs::read_to_string(&manifest_path).unwrap();
    let manifest = toml::from_str::<toml::Value>(&raw).unwrap();
    assert_eq!(
        manifest.get("path").and_then(toml::Value::as_str),
        Some(relative)
    );
    assert_manifest_state(artifact, &manifest, "baseline", baseline);
    assert_manifest_state(artifact, &manifest, "transaction", transaction);
    assert_manifest_state(artifact, &manifest, "external", external);
}

fn assert_manifest_state(
    artifact: &Path,
    manifest: &toml::Value,
    label: &str,
    expected: ExpectedState<'_>,
) {
    let state = manifest
        .get(label)
        .and_then(toml::Value::as_table)
        .unwrap_or_else(|| panic!("manifest is missing [{label}]"));
    let kind = state.get("kind").and_then(toml::Value::as_str);
    let executable = state.get("executable").and_then(toml::Value::as_bool);
    let recorded_hash = state.get("sha256").and_then(toml::Value::as_str);
    let payload = artifact.join(label);
    match expected {
        ExpectedState::Absent => {
            assert_eq!(kind, Some("absent"), "unexpected {label} kind");
            assert_eq!(executable, Some(false), "absent {label} was executable");
            assert!(recorded_hash.is_none(), "absent {label} had a hash");
            assert!(!payload.exists(), "absent {label} had a payload");
        }
        ExpectedState::Regular {
            bytes,
            executable: expected_executable,
        } => {
            assert_eq!(kind, Some("regular"), "unexpected {label} kind");
            assert_eq!(executable, Some(expected_executable));
            let expected_hash = sha256(bytes);
            assert_eq!(recorded_hash, Some(expected_hash.as_str()));
            let metadata = fs::symlink_metadata(&payload).unwrap();
            assert!(metadata.is_file() && !metadata.file_type().is_symlink());
            assert_eq!(fs::read(payload).unwrap(), bytes);
        }
        ExpectedState::Symlink(target) => {
            assert_eq!(kind, Some("symlink"), "unexpected {label} kind");
            assert_eq!(executable, Some(false));
            let expected_hash = sha256(target);
            assert_eq!(recorded_hash, Some(expected_hash.as_str()));
            let metadata = fs::symlink_metadata(&payload).unwrap();
            assert!(metadata.is_file() && !metadata.file_type().is_symlink());
            assert_eq!(fs::read(payload).unwrap(), target);
        }
        ExpectedState::Directory => {
            assert_eq!(kind, Some("directory"), "unexpected {label} kind");
            assert_eq!(executable, Some(false));
            assert!(recorded_hash.is_none(), "directory {label} had a hash");
            assert!(!payload.exists(), "directory {label} had a payload");
        }
        ExpectedState::Other => {
            assert_eq!(kind, Some("other"), "unexpected {label} kind");
            assert_eq!(executable, Some(false));
            assert!(recorded_hash.is_none(), "other {label} had a hash");
            assert!(!payload.exists(), "other {label} had a payload");
        }
    }
}

fn assert_recovery_conflict_failure(output: &Output, relative: &str) {
    assert!(
        !output.status.success(),
        "concurrent writer divergence unexpectedly succeeded\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let error = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        error.contains("recovery conflict"),
        "unexpected error: {error}"
    );
    assert!(
        error.contains(relative),
        "error omitted path {relative:?}: {error}"
    );
    assert!(
        error.contains(".rem/recovery-conflicts"),
        "error omitted artifact directory: {error}"
    );
}

fn assert_external_restore_race_failure(output: &Output, relative: &str) {
    assert!(
        !output.status.success(),
        "external replacement during approved restore unexpectedly succeeded"
    );
    let error = output_text(output);
    assert!(
        error.contains(relative),
        "restore-race error omitted {relative:?}: {error}"
    );
    assert!(
        error.contains("changed")
            || error.contains("replacement")
            || error.contains("refusing")
            || error.contains("preserved"),
        "restore race was not explicitly rejected: {error}"
    );
}

fn assert_artifact_tamper_failure(output: &Output, label: &str) {
    assert!(!output.status.success(), "{label} tamper was accepted");
    let error = output_text(output);
    let explicitly_rejected = (error.contains("artifact") || error.contains("recovery conflict"))
        && (error.contains("tamper")
            || error.contains("invalid")
            || error.contains("does not match")
            || error.contains("must be a regular")
            || error.contains("refusing"));
    assert!(
        explicitly_rejected,
        "{label} was not integrity-rejected; recovery merely repeated the ordinary conflict: {error}"
    );
}

fn assert_lock_released_but_journal_retained(project: &Project, journal: &Path) {
    assert!(journal.join("journal.toml").is_file());
    assert_eq!(project.pending_journals(), vec![journal.to_path_buf()]);
    assert!(
        !project.transaction_root().join("active.lock").exists(),
        "failed transaction retained its process lock"
    );
    assert!(
        !project.transaction_root().join("recovery.lock").exists(),
        "failed recovery retained its recovery lock"
    );
}

fn assert_git_path_absent(project: &Project, relative: &str) {
    assert!(
        !project
            .git(&["cat-file", "-e", &format!("HEAD:{relative}")])
            .status
            .success(),
        "external path entered HEAD: {relative}"
    );
    assert!(
        !project
            .git(&["ls-files", "--error-unmatch", "--", relative])
            .status
            .success(),
        "external path entered the Git index: {relative}"
    );
}

fn git_object(project: &Project, object: &str) -> Vec<u8> {
    let output = project.git(&["show", object]);
    assert!(
        output.status.success(),
        "failed to read Git object {object}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_log_all(project: &Project) -> String {
    project.git_ok(&["log", "--all", "-p", "--format=fuller"])
}

fn git_index_semantics(project: &Project, paths: &[&str]) -> String {
    let mut args = vec!["ls-files", "--stage", "-v", "--"];
    args.extend_from_slice(paths);
    project.git_ok(&args)
}

fn commit_device_rows(project: &Project, commit_id: &str) -> i64 {
    let connection = rusqlite::Connection::open(project.index_path()).unwrap();
    connection
        .query_row(
            "SELECT COUNT(*) FROM commit_devices WHERE commit_id = ?1",
            [commit_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn read_marker_oid(project: &Project, marker: &str) -> String {
    fs::read_to_string(project.vault.join(".git").join(marker))
        .unwrap_or_else(|err| panic!("failed to read Git marker {marker}: {err}"))
        .trim()
        .to_owned()
}

fn commit_parent(project: &Project, commit: &str) -> String {
    project
        .git_ok(&["rev-parse", &format!("{commit}^")])
        .trim()
        .to_owned()
}

fn commit_tree(project: &Project, commit: &str) -> String {
    project
        .git_ok(&["rev-parse", &format!("{commit}^{{tree}}")])
        .trim()
        .to_owned()
}

fn commit_message(project: &Project, commit: &str) -> String {
    project.git_ok(&["show", "-s", "--format=%B", commit])
}

fn trailer_value<'a>(message: &'a str, trailer: &str) -> Option<&'a str> {
    message
        .lines()
        .find_map(|line| line.strip_prefix(trailer).map(str::trim))
}

fn parse_toml_bytes(bytes: &[u8]) -> toml::Value {
    toml::from_str(std::str::from_utf8(bytes).expect("journal was not UTF-8"))
        .expect("journal was not valid TOML")
}

fn toml_string<'a>(value: &'a toml::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(toml::Value::as_str)
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_file_bytes(path: &Path, expected: &[u8], label: &str) {
    let actual = fs::read(path).unwrap();
    assert!(
        actual == expected,
        "{label} changed bytes at {}: expected sha256={}, actual sha256={}, expected_len={}, actual_len={}",
        path.display(),
        sha256(expected),
        sha256(&actual),
        expected.len(),
        actual.len()
    );
}

fn find_regular_file_with_bytes(directory: &Path, expected: &[u8]) -> Option<PathBuf> {
    fs::read_dir(directory).ok()?.find_map(|entry| {
        let path = entry.ok()?.path();
        let metadata = fs::symlink_metadata(&path).ok()?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return None;
        }
        (fs::read(&path).ok()?.as_slice() == expected).then_some(path)
    })
}

fn find_regular_file_containing(directory: &Path, needle: &[u8]) -> Option<PathBuf> {
    fs::read_dir(directory).ok()?.find_map(|entry| {
        let path = entry.ok()?.path();
        let metadata = fs::symlink_metadata(&path).ok()?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return None;
        }
        bytes_contain(&fs::read(&path).ok()?, needle).then_some(path)
    })
}

fn retained_entry_for_inode(project: &Project, device: u64, inode: u64) -> PathBuf {
    retained_entries(&project.retained_root())
        .into_iter()
        .find(|path| {
            fs::metadata(path)
                .map(|metadata| metadata.dev() == device && metadata.ino() == inode)
                .unwrap_or(false)
        })
        .unwrap_or_else(|| panic!("retained inode {device}:{inode} was not durably named"))
}

fn pending_external_restore_directories(project: &Project) -> Vec<PathBuf> {
    let mut pending = fs::read_dir(project.recovery_root())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".external-restore-tx-"))
        })
        .collect::<Vec<_>>();
    pending.sort();
    pending
}

fn external_restore_recovery_directories(project: &Project) -> Vec<PathBuf> {
    let mut pending = fs::read_dir(project.recovery_root())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".external-restore-"))
        })
        .collect::<Vec<_>>();
    pending.sort();
    pending
}

fn write_external_restore_owner_fixture(
    project: &Project,
    variant: &str,
    relative: &str,
    quarantine_bytes: &[u8],
) -> PathBuf {
    let owner_id = ".external-restore-tx-1234567890000000000-4242";
    let owner = project.recovery_root().join(owner_id);
    let namespace = owner.join("namespace");
    fs::create_dir_all(&namespace).unwrap();
    let encoded = format!("utf8:{relative}");
    let quarantine_name = format!("quarantine-{}", "a".repeat(64));
    let desired_name = format!("desired-{}", "b".repeat(64));
    let state_hash = sha256(quarantine_bytes);
    fs::write(namespace.join(&quarantine_name), quarantine_bytes).unwrap();
    let intent = format!(
        "version = 1\npath = {encoded:?}\nquarantine_name = {quarantine_name:?}\ndesired_name = {desired_name:?}\n\n[expected]\nkind = \"regular\"\nsha256 = {state_hash:?}\nexecutable = false\n\n[desired]\nkind = \"absent\"\nexecutable = false\n\n[quarantined]\nkind = \"regular\"\nsha256 = {state_hash:?}\nexecutable = false\n"
    );
    fs::write(
        namespace.join(format!("intent-{}.toml", sha256(encoded.as_bytes()))),
        intent,
    )
    .unwrap();
    if variant != "missing-manifest" {
        let manifest_owner = if variant == "mismatched-manifest" {
            ".external-restore-tx-1234567890000000001-4242"
        } else {
            owner_id
        };
        let manifest_path = if variant == "path-mismatch" {
            "utf8:different-owner-bound-target.bin"
        } else {
            encoded.as_str()
        };
        let manifest = format!(
            "version = 1\nowner_id = {manifest_owner:?}\npath = {manifest_path:?}\nquarantine_name = {quarantine_name:?}\ndesired_name = {desired_name:?}\n\n[expected]\nkind = \"regular\"\nsha256 = {state_hash:?}\nexecutable = false\n\n[desired]\nkind = \"absent\"\nexecutable = false\n"
        );
        fs::write(owner.join("external-restore.toml"), manifest).unwrap();
    }
    if variant == "extra-intent" {
        let extra_encoded = "utf8:extra-unbound-owner-target.bin";
        let extra_quarantine = format!("quarantine-{}", "c".repeat(64));
        let extra_desired = format!("desired-{}", "d".repeat(64));
        let extra_bytes = b"second unbound quarantine remains exact\n";
        let extra_hash = sha256(extra_bytes);
        fs::write(namespace.join(&extra_quarantine), extra_bytes).unwrap();
        let extra_intent = format!(
            "version = 1\npath = {extra_encoded:?}\nquarantine_name = {extra_quarantine:?}\ndesired_name = {extra_desired:?}\n\n[expected]\nkind = \"regular\"\nsha256 = {extra_hash:?}\nexecutable = false\n\n[desired]\nkind = \"absent\"\nexecutable = false\n\n[quarantined]\nkind = \"regular\"\nsha256 = {extra_hash:?}\nexecutable = false\n"
        );
        fs::write(
            namespace.join(format!("intent-{}.toml", sha256(extra_encoded.as_bytes()))),
            extra_intent,
        )
        .unwrap();
    }
    owner
}

fn snapshot_regular_files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn visit(root: &Path, current: &Path, snapshot: &mut Vec<(PathBuf, Vec<u8>)>) {
        let mut children = fs::read_dir(current)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        children.sort();
        for path in children {
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                visit(root, &path, snapshot);
            } else if metadata.is_file() && !metadata.file_type().is_symlink() {
                snapshot.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(path).unwrap(),
                ));
            }
        }
    }

    let mut snapshot = Vec::new();
    visit(root, root, &mut snapshot);
    snapshot
}

fn retained_entries(root: &Path) -> Vec<PathBuf> {
    fn visit(directory: &Path, entries: &mut Vec<PathBuf>) {
        let Ok(children) = fs::read_dir(directory) else {
            return;
        };
        for child in children {
            let path = child.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                visit(&path, entries);
            } else if path.file_name().is_some_and(|name| name == "entry") {
                entries.push(path);
            }
        }
    }

    let mut entries = Vec::new();
    visit(root, &mut entries);
    entries.sort();
    entries
}

fn assert_complete_retained_operations(project: &Project) {
    fn visit(directory: &Path, operations: &mut Vec<PathBuf>) {
        let Ok(children) = fs::read_dir(directory) else {
            return;
        };
        let mut paths = children
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        paths.sort();
        if paths
            .iter()
            .any(|path| path.file_name().is_some_and(|name| name == "manifest.toml"))
        {
            operations.push(directory.to_path_buf());
            return;
        }
        for path in paths {
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                visit(&path, operations);
            }
        }
    }

    let mut operations = Vec::new();
    visit(&project.retained_root(), &mut operations);
    for operation in operations {
        let manifest = operation.join("manifest.toml");
        let entry = operation.join("entry");
        assert!(
            manifest.is_file(),
            "missing manifest at {}",
            operation.display()
        );
        let metadata = fs::symlink_metadata(&entry)
            .unwrap_or_else(|err| panic!("missing retained entry at {}: {err}", entry.display()));
        assert!(
            !metadata.file_type().is_symlink(),
            "completed retention left a symlink entry at {}",
            entry.display()
        );
        let value = parse_toml_bytes(&fs::read(&manifest).unwrap());
        assert_eq!(
            value.get("device").and_then(toml::Value::as_integer),
            Some(metadata.dev() as i64),
            "retained manifest device drifted at {}",
            operation.display()
        );
        assert_eq!(
            value.get("inode").and_then(toml::Value::as_integer),
            Some(metadata.ino() as i64),
            "retained manifest inode drifted at {}",
            operation.display()
        );
    }
}

fn assert_retained_manifest(entry: &Path, relative: &str, initial: &[u8], device: u64, inode: u64) {
    assert_retained_manifest_states(entry, relative, initial, initial, device, inode);
}

fn assert_retained_manifest_states(
    entry: &Path,
    relative: &str,
    expected: &[u8],
    state_at_retention: &[u8],
    device: u64,
    inode: u64,
) {
    let operation = entry.parent().expect("retained entry has no operation dir");
    let manifest = parse_toml_bytes(&fs::read(operation.join("manifest.toml")).unwrap());
    let encoded_path = format!("utf8:{relative}");
    let path_hash = sha256(relative.as_bytes());
    let operation_id = operation
        .file_name()
        .and_then(|value| value.to_str())
        .expect("retained entry has no operation id");
    assert_eq!(toml_string(&manifest, "path"), Some(relative));
    assert_eq!(
        toml_string(&manifest, "path_key"),
        Some(encoded_path.as_str())
    );
    assert_eq!(toml_string(&manifest, "role"), Some("replaced-source"));
    assert_eq!(toml_string(&manifest, "operation_id"), Some(operation_id));
    assert_eq!(
        manifest.get("device").and_then(toml::Value::as_integer),
        Some(device as i64)
    );
    assert_eq!(
        manifest.get("inode").and_then(toml::Value::as_integer),
        Some(inode as i64)
    );
    let owner = operation
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|value| value.to_str())
        .expect("retained entry has no owner id");
    assert_eq!(toml_string(&manifest, "owner_id"), Some(owner));
    assert_eq!(
        operation
            .parent()
            .and_then(Path::file_name)
            .and_then(|value| value.to_str()),
        Some(path_hash.as_str()),
        "retained entry used the wrong original-path digest"
    );
    for (label, bytes) in [
        ("expected", expected),
        ("state_at_retention", state_at_retention),
    ] {
        let state_hash = sha256(bytes);
        let state = manifest
            .get(label)
            .and_then(toml::Value::as_table)
            .unwrap_or_else(|| panic!("retained manifest omitted [{label}]"));
        assert_eq!(
            state.get("kind").and_then(toml::Value::as_str),
            Some("regular")
        );
        assert_eq!(
            state.get("sha256").and_then(toml::Value::as_str),
            Some(state_hash.as_str())
        );
        assert_eq!(
            state.get("executable").and_then(toml::Value::as_bool),
            Some(false)
        );
    }
}

fn assert_retained_root_excluded(project: &Project) {
    assert_eq!(
        project.git_ok(&["ls-files", "--", ".rem/retained-quarantines"]),
        "",
        "retained evidence entered the Git index"
    );
    assert!(
        !project
            .git_ok(&["status", "--short", "--untracked-files=all"])
            .contains("retained-quarantines"),
        "retained evidence appeared in Git status"
    );
    assert!(
        project
            .git_ok(&[
                "check-ignore",
                ".rem/retained-quarantines",
                ".rem/retained-quarantines/sentinel",
            ])
            .lines()
            .count()
            >= 1,
        "retained evidence root is not covered by .gitignore"
    );
}

fn sqlite_memory_body(project: &Project, id: &str) -> Option<String> {
    let connection = rusqlite::Connection::open(project.index_path()).unwrap();
    connection
        .query_row("SELECT body FROM memories WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .ok()
}

fn wait_for_path(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn memory_files(vault: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for directory in [vault.join("memories/short"), vault.join("memories/long")] {
        if !directory.exists() {
            continue;
        }
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "md") {
                files.push(path);
            }
        }
    }
    files
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn added_id(output: &str) -> String {
    output.split_whitespace().last().unwrap().to_owned()
}
