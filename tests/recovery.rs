use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

const FAILPOINT_ENV: &str = "REM_TEST_TRANSACTION_FAILPOINT";

struct RecoveryProject {
    root: PathBuf,
    rem_home: PathBuf,
    vault: PathBuf,
}

impl RecoveryProject {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rem-recovery-{name}-{nonce}-{}",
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
            "https://github.com/example/rem-recovery-test.git",
        ]);
        self.rem_ok(&[
            "init",
            "--root",
            self.vault.to_str().unwrap(),
            "--storage",
            "local",
        ]);
        assert_eq!(self.status_short(), "");
        assert!(self.index_path().is_file());
        assert_no_transaction_residue(self);
    }

    fn rem(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rem"));
        command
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

    fn rem_ok(&self, args: &[&str]) -> String {
        let output = self.rem(args);
        if !output.status.success() {
            panic!(
                "rem command failed: {args:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        String::from_utf8(output.stdout).unwrap()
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
        if !output.status.success() {
            panic!(
                "git command failed: {args:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        String::from_utf8(output.stdout).unwrap()
    }

    fn head(&self) -> String {
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_owned()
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

    fn pending_journals(&self) -> Vec<PathBuf> {
        let mut paths = fs::read_dir(self.transaction_root())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    fn permit_recovery_after_observed_child_exit(&self) {
        #[cfg(not(target_os = "linux"))]
        fs::remove_file(self.transaction_root().join("active.lock")).unwrap();
    }
}

impl Drop for RecoveryProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn recover_after_mutation_restores_head_sources_and_exact_index_snapshot() {
    assert_precommit_crash_rolls_back("after-mutation", "mutated");
}

#[test]
fn recover_after_index_restores_head_sources_and_exact_index_snapshot() {
    assert_precommit_crash_rolls_back("after-index", "indexed");
}

fn assert_precommit_crash_rolls_back(failpoint: &str, expected_phase: &str) {
    let project = RecoveryProject::new(failpoint);
    project.init();
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();
    let crash_token = format!("recovery-{failpoint}-crash-token");

    let crashed = project.rem_at_failpoint(
        failpoint,
        &["add", "--short", &format!("# Interrupted\n{crash_token}")],
    );
    assert_eq!(
        crashed.status.code(),
        Some(86),
        "unexpected failpoint result\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&crashed.stdout),
        String::from_utf8_lossy(&crashed.stderr)
    );
    assert_eq!(project.head(), head_before);
    assert!(memory_sources_contain(&project.vault, &crash_token));

    let journals = project.pending_journals();
    assert_eq!(journals.len(), 1, "expected one durable journal");
    let journal = fs::read_to_string(journals[0].join("journal.toml")).unwrap();
    assert_eq!(journal_field(&journal, "phase"), Some(expected_phase));
    assert!(project.transaction_root().join("active.lock").is_file());

    if failpoint == "after-mutation" {
        assert_eq!(
            fs::read(project.index_path()).unwrap(),
            index_before,
            "mutation failpoint must precede index replacement"
        );
    } else {
        assert_ne!(
            fs::read(project.index_path()).unwrap(),
            index_before,
            "index failpoint should leave the rebuilt index in place"
        );
    }

    project.permit_recovery_after_observed_child_exit();
    let recovered = project.rem_ok(&["recover"]);
    assert!(recovered.contains("rolled-back"), "{recovered}");
    assert_eq!(project.head(), head_before);
    assert_eq!(project.status_short(), "");
    assert!(!memory_sources_contain(&project.vault, &crash_token));
    assert_eq!(fs::read(project.index_path()).unwrap(), index_before);
    assert_no_transaction_residue(&project);

    let follow_up = format!("recovery-{failpoint}-follow-up-token");
    project.rem_ok(&["add", "--short", &format!("# Follow up\n{follow_up}")]);
    assert_ne!(project.head(), head_before);
    assert!(memory_sources_contain(&project.vault, &follow_up));
    assert_eq!(project.status_short(), "");
    assert_no_transaction_residue(&project);
}

#[test]
fn recover_after_commit_completes_only_the_exact_transaction_commit() {
    let project = RecoveryProject::new("after-commit");
    project.init();
    let head_before = project.head();
    let crash_token = "recovery-after-commit-crash-token";

    let crashed = project.rem_at_failpoint(
        "after-commit",
        &["add", "--short", &format!("# Committed\n{crash_token}")],
    );
    assert_eq!(
        crashed.status.code(),
        Some(86),
        "unexpected failpoint result\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&crashed.stdout),
        String::from_utf8_lossy(&crashed.stderr)
    );

    let committed_head = project.head();
    assert_ne!(committed_head, head_before);
    assert_eq!(project.status_short(), "");
    assert!(memory_sources_contain(&project.vault, crash_token));

    let journals = project.pending_journals();
    assert_eq!(journals.len(), 1, "expected one durable journal");
    let transaction_id = journals[0]
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let journal = fs::read_to_string(journals[0].join("journal.toml")).unwrap();
    assert_eq!(journal_field(&journal, "phase"), Some("committed"));
    let device_label = journal_field(&journal, "device_label")
        .expect("new transaction journal must persist the derived device label");
    assert_eq!(
        journal_field(&journal, "commit_id"),
        Some(committed_head.as_str())
    );
    let commit_message = project.git_ok(&["show", "-s", "--format=%B", "HEAD"]);
    assert!(
        commit_message
            .lines()
            .any(|line| line == format!("Rem-Transaction: {transaction_id}")),
        "commit does not contain the journal's exact transaction trailer: {commit_message:?}"
    );
    assert!(
        commit_message
            .lines()
            .any(|line| line == format!("Rem-Device: {device_label}")),
        "commit does not contain the journal's exact device trailer: {commit_message:?}"
    );

    project.permit_recovery_after_observed_child_exit();
    let recovered = project.rem_ok(&["recover"]);
    assert!(recovered.contains("completed"), "{recovered}");
    assert_eq!(project.head(), committed_head);
    assert_eq!(project.status_short(), "");
    assert!(memory_sources_contain(&project.vault, crash_token));
    assert_no_transaction_residue(&project);

    let search = project.rem_ok(&["search", crash_token]);
    assert!(search.contains("Committed"), "{search}");
    project.rem_ok(&[
        "add",
        "--short",
        "# After recovery\nrecovery-after-commit-follow-up-token",
    ]);
    assert_eq!(project.status_short(), "");
    assert_no_transaction_residue(&project);
}

#[test]
fn recover_refuses_a_diverged_non_transaction_commit_and_keeps_the_journal() {
    let project = RecoveryProject::new("diverged");
    project.init();

    let crashed = project.rem_at_failpoint(
        "after-mutation",
        &[
            "add",
            "--short",
            "# Interrupted\nrecovery-diverged-crash-token",
        ],
    );
    assert_eq!(crashed.status.code(), Some(86));
    let journal = project.pending_journals().pop().unwrap();

    fs::write(project.vault.join("diverged.md"), "unrelated direct edit\n").unwrap();
    project.git_ok(&["add", "--all"]);
    project.git_ok(&[
        "-c",
        "user.name=recovery-test",
        "-c",
        "user.email=recovery-test@example.invalid",
        "commit",
        "-m",
        "unrelated divergent commit",
    ]);

    project.permit_recovery_after_observed_child_exit();
    let recovery = project.rem(&["recover"]);
    assert!(
        !recovery.status.success(),
        "diverged recovery unexpectedly succeeded"
    );
    let stderr = String::from_utf8_lossy(&recovery.stderr);
    assert!(
        stderr.contains("not the exact in-flight commit") && stderr.contains("refusing recovery"),
        "unexpected recovery error: {stderr}"
    );
    assert!(journal.join("journal.toml").is_file());
    assert_eq!(project.pending_journals(), vec![journal]);
}

fn assert_no_transaction_residue(project: &RecoveryProject) {
    let entries = fs::read_dir(project.transaction_root())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert!(
        entries.is_empty(),
        "transaction residue remains: {entries:?}"
    );
}

fn memory_sources_contain(vault: &Path, needle: &str) -> bool {
    [vault.join("memories/short"), vault.join("memories/long")]
        .into_iter()
        .filter(|directory| directory.is_dir())
        .flat_map(|directory| fs::read_dir(directory).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "md"))
        .any(|path| fs::read_to_string(path).unwrap().contains(needle))
}

fn journal_field<'a>(journal: &'a str, key: &str) -> Option<&'a str> {
    journal.lines().find_map(|line| {
        let (candidate, value) = line.split_once(" = ")?;
        (candidate == key).then(|| value.trim_matches('"'))
    })
}
