use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Barrier},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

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
        let root = std::env::temp_dir().join(format!("rem-cli-{name}-{nonce}"));
        let rem_home = root.join("home");
        let vault = root.join("vault");
        fs::create_dir_all(&root).unwrap();

        Self {
            root,
            rem_home,
            vault,
        }
    }

    fn rem(&self, args: &[&str]) -> Output {
        self.rem_in(args, &self.root)
    }

    fn rem_in(&self, args: &[&str], cwd: &Path) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_with_env(&self, args: &[&str], set: &[(&str, &str)], remove: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rem"));
        command
            .env("REM_HOME", &self.rem_home)
            .current_dir(&self.root)
            .args(args);
        for (key, value) in set {
            command.env(key, value);
        }
        for key in remove {
            command.env_remove(key);
        }
        command.output().unwrap()
    }

    fn rem_ok_with_env(&self, args: &[&str], set: &[(&str, &str)]) -> String {
        let output = self.rem_with_env(args, set, &[]);
        if !output.status.success() {
            panic!(
                "command failed: {:?}\nstdout:\n{}\nstderr:\n{}",
                args,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        String::from_utf8(output.stdout).unwrap()
    }

    fn rem_ok(&self, args: &[&str]) -> String {
        self.rem_ok_in(args, &self.root)
    }

    fn rem_ok_in(&self, args: &[&str], cwd: &Path) -> String {
        let output = self.rem_in(args, cwd);
        if !output.status.success() {
            panic!(
                "command failed: {:?}\nstdout:\n{}\nstderr:\n{}",
                args,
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
            "command unexpectedly succeeded: {:?}",
            args
        );
        String::from_utf8_lossy(&output.stderr).to_string()
    }

    fn rem_with_stdin(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .current_dir(&self.root)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn rem_ok_with_stdin(&self, args: &[&str], stdin: &str) -> String {
        let output = self.rem_with_stdin(args, stdin);
        if !output.status.success() {
            panic!(
                "command failed: {:?}\nstdout:\n{}\nstderr:\n{}",
                args,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        String::from_utf8(output.stdout).unwrap()
    }

    fn git_in(args: &[&str], cwd: &Path) -> Output {
        Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .output()
            .unwrap()
    }

    fn git_ok(&self, args: &[&str]) -> String {
        Self::git_ok_in(args, &self.vault)
    }

    fn git_ok_in(args: &[&str], cwd: &Path) -> String {
        let output = Self::git_in(args, cwd);
        if !output.status.success() {
            panic!(
                "git failed: {:?}\nstdout:\n{}\nstderr:\n{}",
                args,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        String::from_utf8(output.stdout).unwrap()
    }

    fn init_git_vault(&self) {
        Self::init_git_repo(&self.vault);
    }

    fn init_git_repo(path: &Path) {
        fs::create_dir_all(path).unwrap();
        Self::git_ok_in(&["init"], path);
        Self::git_ok_in(
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/example/rem-test.git",
            ],
            path,
        );
    }

    fn init_rem(&self, storage: &str) {
        self.init_git_vault();
        self.rem_ok(&[
            "init",
            "--root",
            path_str(&self.vault),
            "--storage",
            storage,
        ]);
        assert_git_clean(self);
    }

    fn head(&self) -> String {
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_string()
    }

    fn last_commit_subject(&self) -> String {
        self.git_ok(&["log", "-1", "--pretty=%s"])
            .trim()
            .to_string()
    }

    fn tracked_files(&self) -> String {
        self.git_ok(&["ls-tree", "-r", "--name-only", "HEAD"])
    }

    fn status_short(&self) -> String {
        self.git_ok(&["status", "--short"])
    }

    fn git_commit_all(&self, message: &str) {
        self.git_ok(&["add", "--all"]);
        self.git_ok(&[
            "-c",
            "user.name=rem-test",
            "-c",
            "user.email=rem-test@example.invalid",
            "commit",
            "-m",
            message,
        ]);
    }

    fn create_unmerged_conflict(&self) {
        let conflict = self.vault.join("conflict.md");
        fs::write(&conflict, "base\n").unwrap();
        self.git_commit_all("base conflict fixture");

        let base_branch = self.git_ok(&["branch", "--show-current"]);
        let base_branch = base_branch.trim();
        self.git_ok(&["switch", "-c", "other"]);
        fs::write(&conflict, "other\n").unwrap();
        self.git_commit_all("other conflict fixture");

        self.git_ok(&["switch", base_branch]);
        fs::write(&conflict, "main\n").unwrap();
        self.git_commit_all("main conflict fixture");

        let merge = Self::git_in(&["merge", "other"], &self.vault);
        assert!(
            !merge.status.success(),
            "merge unexpectedly succeeded\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&merge.stdout),
            String::from_utf8_lossy(&merge.stderr)
        );
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn init_requires_git_repository_and_supported_origin() {
    let project = TempProject::new("init-git-required");
    let error = project.rem_err(&["init", "--root", path_str(&project.vault)]);
    assert!(error.contains("Git working tree"));

    fs::create_dir_all(&project.vault).unwrap();
    TempProject::git_ok_in(&["init"], &project.vault);
    let error = project.rem_err(&["init", "--root", path_str(&project.vault)]);
    assert!(error.contains("remote origin"));

    TempProject::git_ok_in(
        &[
            "remote",
            "add",
            "origin",
            "https://example.com/acme/rem.git",
        ],
        &project.vault,
    );
    let error = project.rem_err(&["init", "--root", path_str(&project.vault)]);
    assert!(error.contains("GitHub or GitLab"));

    let doctor = project.rem_ok(&["doctor"]);
    assert!(doctor.contains("no profiles configured"));
}

#[test]
fn init_add_list_show_update_delete_flow() {
    let project = TempProject::new("crud");
    project.init_rem("local");

    assert!(project.vault.join("memories/short").is_dir());
    assert!(project.vault.join("memories/long").is_dir());
    assert!(project.vault.join("policies/short.md").is_file());
    assert!(project.tracked_files().contains(".gitignore"));
    assert!(project.tracked_files().contains("policies/short.md"));

    let added = project.rem_ok(&[
        "add",
        "--short",
        "--tag",
        "rust",
        "--scope",
        "project",
        "--kind",
        "decision",
        "# Rust Decision\nUse Markdown as canonical memory.",
    ]);
    let id = added.split_whitespace().last().unwrap().to_string();
    assert_eq!(
        project.last_commit_subject(),
        format!("rem: add short memory {id}")
    );

    let listed = project.rem_ok(&["list", "--short"]);
    assert!(listed.contains(&id));
    assert!(listed.contains("Rust Decision"));

    let shown = project.rem_ok(&["show", &id]);
    assert!(shown.contains("type: short"));
    assert!(shown.contains("Use Markdown as canonical memory."));

    project.rem_ok(&["update", &id, "# Updated\nUse SQLite only as cache."]);
    assert_eq!(
        project.last_commit_subject(),
        format!("rem: update memory {id}")
    );
    let updated = project.rem_ok(&["show", &id]);
    assert!(updated.contains("Use SQLite only as cache."));

    project.rem_ok(&["delete", &id]);
    assert_eq!(
        project.last_commit_subject(),
        format!("rem: archive memory {id}")
    );
    assert!(
        project
            .vault
            .join("archive")
            .read_dir()
            .unwrap()
            .next()
            .is_some()
    );
    assert_git_clean(&project);
}

#[test]
fn device_labels_commit_and_migrate_legacy_history_without_rewriting_it() {
    let project = TempProject::new("device-label-migration");
    let native_id = "00112233-4455-6677-8899-AABBCCDDEEFF";
    let other_native_id = "10112233-4455-6677-8899-AABBCCDDEEFF";
    let test_env = [("REM_TEST_MACHINE_ID", native_id)];
    let other_test_env = [("REM_TEST_MACHINE_ID", other_native_id)];
    project.init_git_vault();
    project.rem_ok_with_env(
        &[
            "init",
            "--root",
            path_str(&project.vault),
            "--storage",
            "git",
        ],
        &test_env,
    );

    let initial_commit = project.head();
    let initial_message = project.git_ok(&["show", "-s", "--format=%B", &initial_commit]);
    let device_label = initial_message
        .lines()
        .find_map(|line| line.strip_prefix("Rem-Device: "))
        .expect("REM init commit must contain a device label")
        .to_string();
    assert!(
        device_label.starts_with(&format!("{}-", std::env::consts::OS)),
        "unexpected device label: {device_label}"
    );
    assert_eq!(
        device_label.len(),
        std::env::consts::OS.len() + 1 + 32,
        "device label must expose only a 128-bit pseudonym"
    );
    assert!(!initial_message.contains(native_id));

    fs::write(project.vault.join("legacy.md"), "legacy manual commit\n").unwrap();
    project.git_commit_all("manual commit without a device trailer");
    let legacy_commit = project.head();
    let history_before = project.git_ok(&["rev-list", "--all"]);

    let rebuild = project.rem_ok_with_env(&["rebuild"], &test_env);
    assert!(rebuild.contains("commits=2"), "{rebuild}");
    assert!(rebuild.contains("devices=1"), "{rebuild}");
    assert!(rebuild.contains("undefined_commits=1"), "{rebuild}");
    assert_eq!(project.git_ok(&["rev-list", "--all"]), history_before);

    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    let indexed_initial = conn
        .query_row(
            "SELECT device_label FROM commit_devices WHERE commit_id = ?1",
            [&initial_commit],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    let indexed_legacy = conn
        .query_row(
            "SELECT device_label FROM commit_devices WHERE commit_id = ?1",
            [&legacy_commit],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    assert_eq!(indexed_initial, device_label);
    assert_eq!(indexed_legacy, "UNDEFINED");
    drop(conn);

    project.rem_ok_with_env(
        &[
            "add",
            "--short",
            "# Device indexed\npost-commit cache update",
        ],
        &test_env,
    );
    let labeled_commit = project.head();
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT device_label FROM commit_devices WHERE commit_id = ?1",
            [&labeled_commit],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        device_label,
        "the post-commit cache update must include the commit just created"
    );
    drop(conn);

    project.rem_ok_with_env(
        &[
            "add",
            "--short",
            "# Other device indexed\nsecond device cache update",
        ],
        &other_test_env,
    );
    let other_device_commit = project.head();
    let other_message = project.git_ok(&["show", "-s", "--format=%B", &other_device_commit]);
    let other_device_label = other_message
        .lines()
        .find_map(|line| line.strip_prefix("Rem-Device: "))
        .expect("second REM device commit must contain a device label");
    assert_ne!(other_device_label, device_label);
    assert!(!other_message.contains(other_native_id));

    let conn = rusqlite::Connection::open(&index_path).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT device_label FROM commit_devices WHERE commit_id = ?1",
            [&other_device_commit],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        other_device_label
    );
    conn.execute_batch("DROP TABLE commit_devices; DROP TABLE commit_device_meta;")
        .unwrap();
    drop(conn);

    let doctor = project.rem_ok_with_env(&["doctor"], &test_env);
    assert!(doctor.contains("device label:"), "{doctor}");
    assert!(
        doctor.contains("commit device cache schema missing or stale"),
        "{doctor}"
    );
    let migrated = project.rem_ok_with_env(&["rebuild"], &test_env);
    assert!(migrated.contains("commits=4"), "{migrated}");
    assert!(migrated.contains("devices=2"), "{migrated}");
    assert!(migrated.contains("undefined_commits=1"), "{migrated}");
    assert_eq!(project.git_ok(&["rev-list", "--all"]), {
        let mut expected = format!("{other_device_commit}\n{labeled_commit}\n");
        expected.push_str(&history_before);
        expected
    });
    assert_git_clean(&project);
}

#[test]
fn unavailable_native_identity_uses_undefined_without_blocking_commits() {
    let project = TempProject::new("undefined-device-label");
    project.init_git_vault();
    project.rem_ok_with_env(
        &[
            "init",
            "--root",
            path_str(&project.vault),
            "--storage",
            "git",
        ],
        &[("REM_TEST_MACHINE_ID", "0000-0000-0000-0000")],
    );

    let commit_message = project.git_ok(&["show", "-s", "--format=%B", "HEAD"]);
    assert!(
        commit_message
            .lines()
            .any(|line| line == "Rem-Device: UNDEFINED"),
        "{commit_message}"
    );
    let conn = rusqlite::Connection::open(project.vault.join(".rem/cache/index.sqlite")).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT device_label FROM commit_devices WHERE commit_id = ?1",
            [project.head()],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        "UNDEFINED"
    );
    drop(conn);

    let doctor = project.rem_ok_with_env(
        &["doctor"],
        &[("REM_TEST_MACHINE_ID", "0000-0000-0000-0000")],
    );
    assert!(doctor.contains("device label is UNDEFINED"), "{doctor}");
    assert!(
        doctor.contains("commit device cache ready commits=1 devices=0 undefined=1"),
        "{doctor}"
    );
    assert_git_clean(&project);
}

#[test]
fn doctor_rejects_valid_looking_but_misattributed_device_cache_rows() {
    let project = TempProject::new("device-cache-misattribution");
    let test_env = [("REM_TEST_MACHINE_ID", "00112233445566778899aabbccddeeff")];
    project.init_git_vault();
    project.rem_ok_with_env(
        &[
            "init",
            "--root",
            path_str(&project.vault),
            "--storage",
            "git",
        ],
        &test_env,
    );

    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    conn.execute(
        "UPDATE commit_devices SET device_label = ?1 WHERE commit_id = ?2",
        ["windows-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", &project.head()],
    )
    .unwrap();
    drop(conn);

    let doctor = project.rem_ok_with_env(&["doctor"], &test_env);
    assert!(
        !doctor.contains("commit device cache ready"),
        "tampered cache was reported ready: {doctor}"
    );
    assert!(
        doctor.contains("does not match reachable Git history"),
        "doctor did not explain the derived-cache mismatch: {doctor}"
    );

    project.rem_ok_with_env(&["rebuild"], &test_env);
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    conn.execute("DELETE FROM commit_devices", []).unwrap();
    drop(conn);
    let missing = project.rem_ok_with_env(&["doctor"], &test_env);
    assert!(
        missing.contains("does not match reachable Git history"),
        "missing row was not detected: {missing}"
    );

    project.rem_ok_with_env(&["rebuild"], &test_env);
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    conn.execute(
        "INSERT INTO commit_devices (commit_id, device_label) VALUES (?1, 'UNDEFINED')",
        ["f".repeat(40)],
    )
    .unwrap();
    drop(conn);
    let extra = project.rem_ok_with_env(&["doctor"], &test_env);
    assert!(
        extra.contains("does not match reachable Git history"),
        "extra row was not detected: {extra}"
    );

    project.rem_ok_with_env(&["rebuild"], &test_env);
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    conn.execute(
        "UPDATE commit_devices SET commit_id = 'invalid-object-id'",
        [],
    )
    .unwrap();
    drop(conn);
    let invalid_id = project.rem_ok_with_env(&["doctor"], &test_env);
    assert!(
        invalid_id.contains("invalid id"),
        "invalid object id was not detected: {invalid_id}"
    );

    project.rem_ok_with_env(&["rebuild"], &test_env);
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    conn.execute("UPDATE commit_devices SET device_label = 'UNDEFINED '", [])
        .unwrap();
    drop(conn);
    let invalid_label = project.rem_ok_with_env(&["doctor"], &test_env);
    assert!(
        invalid_label.contains("invalid label"),
        "invalid device label was not detected: {invalid_label}"
    );

    project.rem_ok_with_env(&["rebuild"], &test_env);
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    conn.execute("UPDATE commit_device_meta SET schema_version = 99", [])
        .unwrap();
    drop(conn);
    let stale_schema = project.rem_ok_with_env(&["doctor"], &test_env);
    assert!(
        stale_schema.contains("schema missing or stale"),
        "unknown schema version was not detected: {stale_schema}"
    );

    project.rem_ok_with_env(&["rebuild"], &test_env);
    let repaired = project.rem_ok_with_env(&["doctor"], &test_env);
    assert!(
        repaired.contains("commit device cache ready commits=1 devices=1 undefined=0"),
        "{repaired}"
    );
    assert_git_clean(&project);
}

#[cfg(unix)]
#[test]
fn commit_message_hook_cannot_create_a_git_sqlite_device_attribution_split_brain() {
    let project = TempProject::new("device-trailer-hook-split-brain");
    let test_env = [("REM_TEST_MACHINE_ID", "00112233445566778899aabbccddeeff")];
    project.init_git_vault();
    project.rem_ok_with_env(
        &[
            "init",
            "--root",
            path_str(&project.vault),
            "--storage",
            "git",
        ],
        &test_env,
    );
    let head_before = project.head();
    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let index_before = fs::read(&index_path).unwrap();

    let hook = project.vault.join(".git/hooks/commit-msg");
    fs::write(
        &hook,
        "#!/bin/sh\nsed '/^$/d' \"$1\" > \"$1.rem-device\" || exit 1\nmv \"$1.rem-device\" \"$1\"\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&hook).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&hook, permissions).unwrap();

    let output = project.rem_with_env(
        &[
            "add",
            "--short",
            "# Hook attack\nadversarial-device-hook-token",
        ],
        &test_env,
        &[],
    );
    assert!(
        !output.status.success(),
        "hook-created non-trailer message unexpectedly committed"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Git hooks changed the commit or commit topology"),
        "unexpected error: {stderr}"
    );
    assert_eq!(project.head(), head_before);
    assert_eq!(fs::read(&index_path).unwrap(), index_before);
    assert!(
        !project
            .git_ok(&["log", "--all", "-p"])
            .contains("adversarial-device-hook-token")
    );
    assert_git_clean(&project);
}

#[test]
fn color_policy_styles_human_output_without_breaking_pipes() {
    let project = TempProject::new("color-output");
    project.init_rem("git");
    let added = project.rem_ok(&[
        "add",
        "--long",
        "--scope",
        "project",
        "--kind",
        "decision",
        "# Color Contract\nKeep machine output stable.",
    ]);
    let id = added.split_whitespace().last().unwrap();

    let piped = project.rem_with_env(
        &["list"],
        &[],
        &["NO_COLOR", "CLICOLOR", "CLICOLOR_FORCE", "FORCE_COLOR"],
    );
    assert!(piped.status.success());
    let piped = String::from_utf8(piped.stdout).unwrap();
    assert!(piped.contains(&format!("{id}\tlong\tproject\tdecision\tColor Contract")));
    assert!(!piped.contains("ID\tTYPE\tSCOPE\tKIND\tTITLE"));
    assert!(!piped.contains("\u{1b}["));

    let always = project.rem_ok(&["--color", "always", "list"]);
    assert!(always.contains(id));
    assert!(always.contains("\u{1b}["));

    let forced = project.rem_with_env(
        &["list"],
        &[("CLICOLOR_FORCE", "1")],
        &["NO_COLOR", "CLICOLOR", "FORCE_COLOR"],
    );
    assert!(forced.status.success());
    assert!(
        String::from_utf8(forced.stdout)
            .unwrap()
            .contains("\u{1b}[")
    );

    let no_color = project.rem_with_env(
        &["list"],
        &[("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")],
        &["CLICOLOR", "FORCE_COLOR"],
    );
    assert!(no_color.status.success());
    assert!(
        !String::from_utf8(no_color.stdout)
            .unwrap()
            .contains("\u{1b}[")
    );

    let never = project.rem_with_env(
        &["--color", "never", "list"],
        &[("CLICOLOR_FORCE", "1")],
        &["NO_COLOR", "CLICOLOR", "FORCE_COLOR"],
    );
    assert!(never.status.success());
    assert!(!String::from_utf8(never.stdout).unwrap().contains("\u{1b}["));

    let shown = project.rem_ok(&["--color", "always", "show", id]);
    assert!(shown.contains("\u{1b}["));
    assert!(shown.contains("# Color Contract"));

    let vector = project.rem_ok(&["--color", "always", "search", "--vector", "color"]);
    assert!(vector.contains("\u{1b}["));
    assert!(vector.contains(id));
    assert!(vector.contains("vector"));
}

#[test]
fn init_can_accept_preexisting_external_files() {
    let project = TempProject::new("init-accept-external");
    project.init_git_vault();
    fs::write(project.vault.join("README.md"), "# Existing vault\n").unwrap();

    project.rem_ok(&[
        "init",
        "--root",
        path_str(&project.vault),
        "--accept-external",
    ]);

    assert!(project.tracked_files().contains("README.md"));
    assert_git_clean(&project);
}

#[test]
fn init_can_restore_preexisting_external_files() {
    let project = TempProject::new("init-restore-external");
    project.init_git_vault();
    fs::write(project.vault.join("scratch.md"), "# Scratch\n").unwrap();

    let restore_approval = format!("init:{}", project.vault.display());
    project.rem_ok(&[
        "init",
        "--root",
        path_str(&project.vault),
        "--restore-external",
        "--approve-restore-external",
        &restore_approval,
    ]);

    assert!(!project.vault.join("scratch.md").exists());
    assert!(!project.tracked_files().contains("scratch.md"));
    assert_git_clean(&project);
}

#[test]
fn promote_rebuild_search_and_doctor_flow() {
    let project = TempProject::new("search");
    project.init_rem("git");
    let added = project.rem_ok(&[
        "add",
        "--short",
        "--tag",
        "sqlite",
        "# Search Design\nSQLite FTS5 provides BM25 ranking.",
    ]);
    let id = added.split_whitespace().last().unwrap().to_string();

    let grep = project.rem_ok(&["search", "--grep", "BM25"]);
    assert!(grep.contains(&id));

    let promoted = project.rem_ok(&["promote", &id]);
    let long_id = promoted.split_whitespace().last().unwrap().to_string();
    assert_ne!(id, long_id);
    assert_eq!(
        project.last_commit_subject(),
        format!("rem: promote memory {id} to {long_id}")
    );

    let rebuild = project.rem_ok(&["rebuild"]);
    assert!(rebuild.contains("indexed=2"));
    assert!(project.vault.join(".rem/cache/index.sqlite").is_file());

    let bm25 = project.rem_ok(&["search", "--bm25", "SQLite"]);
    assert!(bm25.contains("Search Design"));
    assert!(!bm25.contains("-0.000"));

    let doctor = project.rem_ok(&["doctor"]);
    assert!(doctor.contains("active_profile: default"));
    assert!(doctor.contains("index diagnostics are clean"));
    assert!(doctor.contains(".gitignore excludes .rem/cache/"));
    assert!(doctor.contains(".gitignore excludes .rem/tx/"));
    assert!(doctor.contains("Git remote origin is supported"));

    let vector = project.rem_ok(&["search", "--vector", "SQLite"]);
    assert!(vector.contains("Search Design"));
    assert!(vector.contains("\tvector\t"));
    assert!(!vector.contains("-0.000"));
}

#[test]
fn profile_commands_manage_multiple_vaults() {
    let project = TempProject::new("profiles");
    let second = project.root.join("second-vault");
    project.init_git_vault();
    TempProject::init_git_repo(&second);

    project.rem_ok(&[
        "profile",
        "add",
        "alpha",
        path_str(&project.vault),
        "--storage",
        "obsidian",
    ]);
    project.rem_ok(&[
        "profile",
        "add",
        "beta",
        path_str(&second),
        "--storage",
        "local",
    ]);
    project.rem_ok(&["profile", "use", "beta"]);
    let shown = project.rem_ok(&["profile", "show"]);

    assert!(shown.contains("name = beta"));
    assert!(shown.contains(path_str(&second)));
}

#[test]
fn doctor_without_profile_reports_actionable_warning() {
    let project = TempProject::new("doctor-empty");
    let output = project.rem_ok(&["doctor"]);

    assert!(output.contains("no profiles configured"));
    assert!(output.contains("rem init --root <path>"));
}

#[test]
fn tui_alias_is_not_a_supported_command() {
    let project = TempProject::new("no-tui-alias");
    let help = project.rem_ok(&["--help"]);
    assert!(help.contains("configure"));
    assert!(
        !help
            .lines()
            .any(|line| line.trim_start().starts_with("tui"))
    );

    let error = project.rem_err(&["tui"]);
    assert!(error.contains("unrecognized subcommand"));
}

#[test]
fn root_help_groups_commands_by_purpose() {
    let project = TempProject::new("grouped-root-help");
    let help = project.rem_ok(&["--help"]);

    let setup = help.find("Setup & Configuration:").unwrap();
    let read = help.find("Read & Search:").unwrap();
    let create = help.find("Create & Change:").unwrap();
    let review = help.find("Review & Maintenance:").unwrap();
    let command_help = help.find("Help:").unwrap();
    let options = help.find("Options:").unwrap();
    assert!(setup < read && read < create && create < review);
    assert!(review < command_help && command_help < options);

    let setup_section = &help[setup..read];
    for command in ["configure", "init", "profile", "config"] {
        assert!(setup_section.contains(&format!("  {command}")));
    }

    let read_section = &help[read..create];
    for command in ["list", "show", "search", "facts"] {
        assert!(read_section.contains(&format!("  {command}")));
    }

    let create_section = &help[create..review];
    for command in [
        "add",
        "append",
        "update",
        "edit",
        "supersede",
        "promote",
        "delete",
    ] {
        assert!(create_section.contains(&format!("  {command}")));
    }

    let review_section = &help[review..command_help];
    for command in ["review", "commit", "rebuild", "doctor"] {
        assert!(review_section.contains(&format!("  {command}")));
    }

    assert!(!help.contains("\nCommands:\n"));
    assert!(help.contains("--color <COLOR>"));
    assert!(help.contains("--version"));
}

#[test]
fn grouped_root_help_preserves_subcommand_help_routes() {
    let project = TempProject::new("grouped-help-routes");
    let direct = project.rem_ok(&["add", "--help"]);
    let delegated = project.rem_ok(&["help", "add"]);

    assert!(direct.contains("Usage: rem add"));
    assert!(direct.contains("--source-id"));
    assert_eq!(delegated, direct);
}

#[test]
fn expected_user_errors_are_concise() {
    let project = TempProject::new("concise-errors");
    project.init_rem("local");
    let error = project.rem_err(&["add", "--short"]);

    assert!(error.contains("memory body cannot be empty"));
    assert!(!error.contains("Location:"));
    assert!(!error.contains("Backtrace"));
}

#[test]
fn malformed_memory_keeps_valid_reads_but_strict_rebuild_fails() {
    let project = TempProject::new("malformed-memory");
    project.init_rem("local");
    let added = project.rem_ok(&["add", "--short", "# Healthy\nalpha survives bad neighbor"]);
    let id = added.split_whitespace().last().unwrap().to_string();
    fs::write(
        project.vault.join("memories/short/bad.md"),
        "this is not a rem memory",
    )
    .unwrap();

    let listed = project.rem_ok(&["list"]);
    assert!(listed.contains(&id));

    let shown = project.rem_ok(&["show", &id]);
    assert!(shown.contains("alpha survives bad neighbor"));

    let grep = project.rem_ok(&["search", "--grep", "alpha"]);
    assert!(grep.contains(&id));

    let rebuild = project.rem_err(&["rebuild"]);
    assert!(rebuild.contains("reindex produced 1 diagnostics"));
    assert!(rebuild.contains("failed to parse memory"));
    let cached = project.rem_ok(&["search", "--bm25", "alpha"]);
    assert!(cached.contains(&id));
}

#[test]
fn duplicate_memory_ids_fail_strict_rebuild_without_replacing_index() {
    let project = TempProject::new("duplicate-ids");
    project.init_rem("local");
    let added = project.rem_ok(&["add", "--short", "# Duplicate\nsame id should diagnose"]);
    let id = added.split_whitespace().last().unwrap().to_string();
    fs::copy(
        project.vault.join(format!("memories/short/{id}.md")),
        project.vault.join("memories/long/duplicate.md"),
    )
    .unwrap();

    let index_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();
    let rebuild = project.rem_err(&["rebuild"]);
    assert!(rebuild.contains("reindex produced 1 diagnostics"));
    assert!(rebuild.contains("duplicate memory id"));
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before
    );

    let bm25 = project.rem_ok(&["search", "--bm25", "Duplicate"]);
    assert!(bm25.contains(&id));
}

#[test]
fn indexed_search_empty_features_and_no_overlap_return_empty_success() {
    let project = TempProject::new("bm25-punctuation");
    project.init_rem("local");
    project.rem_ok(&["add", "--short", "# Punctuation\nSearch works"]);
    project.rem_ok(&["rebuild"]);

    for mode in ["--bm25", "--vector", "--all"] {
        let output = project.rem_ok(&["search", mode, "!!! 🧠"]);
        assert!(
            output.trim().is_empty(),
            "{mode} unexpectedly matched punctuation-only query: {output:?}"
        );
    }

    let no_overlap = project.rem_ok(&["search", "--vector", "zzzxqvplmokn"]);
    assert!(no_overlap.trim().is_empty());
}

#[test]
fn bm25_multi_term_query_requires_all_terms() {
    let project = TempProject::new("bm25-all-terms");
    project.init_rem("local");
    project.rem_ok(&["add", "--short", "# Alpha Beta\nalpha beta"]);
    project.rem_ok(&["add", "--short", "# Alpha Gamma\nalpha gamma"]);
    project.rem_ok(&["rebuild"]);

    let output = project.rem_ok(&["search", "--bm25", "alpha beta"]);
    assert!(output.contains("Alpha Beta"));
    assert!(!output.contains("Alpha Gamma"));
}

#[test]
fn bm25_common_term_scores_remain_visible_and_ranked() {
    let project = TempProject::new("bm25-visible-scores");
    project.init_rem("local");
    let frequent = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Frequent\ncommon common common filler filler filler filler filler",
    ]));
    let single = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Single\ncommon filler filler filler filler filler filler filler",
    ]));

    let rows = search_rows(&project.rem_ok(&["search", "--bm25", "common"]));
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, frequent);
    assert_eq!(rows[1].id, single);
    assert!(
        rows[0].score > rows[1].score,
        "BM25 score formatting hid the ranking difference: {rows:?}"
    );
    assert_search_rows_valid(&rows);
}

#[test]
fn inactive_memories_do_not_change_bm25_or_vector_corpus_scores() {
    let project = TempProject::new("inactive-search-corpus");
    project.init_rem("local");
    write_memory_fixture(
        &project.vault.join("memories/short/active-alpha.md"),
        "active-alpha",
        "active",
        "# Active Alpha\ncorpusneedle alpha recovery guidance",
    );
    write_memory_fixture(
        &project.vault.join("memories/short/active-beta.md"),
        "active-beta",
        "active",
        "# Active Beta\ncorpusneedle beta recovery guidance",
    );
    project.rem_ok(&["rebuild"]);

    let bm25_before = project.rem_ok(&["search", "--bm25", "corpusneedle recovery"]);
    let vector_before = project.rem_ok(&["search", "--vector", "corpusneedle recovery"]);

    for index in 0..20 {
        let id = format!("inactive-distractor-{index:02}");
        write_memory_fixture(
            &project.vault.join(format!("archive/{id}.md")),
            &id,
            "archived",
            "# Inactive Distractor\ncorpusneedle corpusneedle recovery recovery distractor",
        );
    }
    project.rem_ok(&["rebuild"]);

    assert_eq!(
        project.rem_ok(&["search", "--bm25", "corpusneedle recovery"]),
        bm25_before,
        "archived memories changed the active BM25 corpus statistics"
    );
    assert_eq!(
        project.rem_ok(&["search", "--vector", "corpusneedle recovery"]),
        vector_before,
        "archived memories changed the active vector corpus statistics"
    );
}

#[test]
fn vector_search_handles_typos_unicode_and_is_deterministic() {
    let project = TempProject::new("vector-ranking");
    project.init_rem("local");
    let sqlite = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "--tag",
        "database",
        "# SQLite Reliability\nSQLite write ahead logging supports local database backup recovery.",
    ]));
    let kubernetes = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "--tag",
        "cluster",
        "# Kubernetes Operations\nContainer orchestration rollout health probes and deployment recovery.",
    ]));
    let korean = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "--tag",
        "한글",
        "# 로컬 검색\n로컬 벡터 검색은 네트워크 없이 동작한다.",
    ]));
    let cafe = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Café Notes\nRésumé normalization handles naïve Unicode text.",
    ]));

    let typo_output = project.rem_ok(&["search", "--vector", "kubernets orchestration"]);
    let typo_rows = search_rows(&typo_output);
    assert_eq!(
        typo_rows.first().map(|row| row.id.as_str()),
        Some(kubernetes.as_str())
    );
    assert!(typo_rows.iter().all(|row| row.source == "vector"));
    assert_search_rows_valid(&typo_rows);
    assert_eq!(
        typo_output,
        project.rem_ok(&["search", "--vector", "kubernets orchestration",]),
        "vector search must be deterministic across identical runs"
    );

    let full_width =
        search_rows(&project.rem_ok(&["search", "--vector", "ＳＱＬＩＴＥ reliability"]));
    assert_eq!(
        full_width.first().map(|row| row.id.as_str()),
        Some(sqlite.as_str())
    );

    let korean_rows = search_rows(&project.rem_ok(&["search", "--vector", "벡터 검색"]));
    assert_eq!(
        korean_rows.first().map(|row| row.id.as_str()),
        Some(korean.as_str())
    );

    let decomposed =
        search_rows(&project.rem_ok(&["search", "--vector", "Cafe\u{301} re\u{301}sume\u{301}"]));
    assert_eq!(
        decomposed.first().map(|row| row.id.as_str()),
        Some(cafe.as_str())
    );
}

#[test]
fn vector_search_case_folds_greek_final_sigma() {
    let project = TempProject::new("vector-greek-final-sigma");
    project.init_rem("local");
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Greek ος\nThe Greek final sigma ος stays searchable.",
    ]));
    project.rem_ok(&["rebuild"]);

    let rows = search_rows(&project.rem_ok(&["search", "--vector", "ΟΣ"]));
    assert_eq!(rows.first().map(|row| row.id.as_str()), Some(id.as_str()));
    assert_eq!(search_row_by_id(&rows, &id).source, "vector");
}

#[test]
fn all_search_fuses_sources_canonically_and_deduplicates_ids() {
    let project = TempProject::new("hybrid-search");
    project.init_rem("local");
    let exact = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Hybrid Needle\nhybrid needle exact retrieval anchor",
    ]));
    let reordered = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Reordered Terms\nmigration plan for a relational database schema",
    ]));
    let typo = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Kubernetes Operations\ncontainer orchestration rollout health probes",
    ]));

    let auto = search_rows(&project.rem_ok(&["search", "hybrid needle"]));
    let auto_exact = search_row_by_id(&auto, &exact);
    assert_eq!(auto_exact.source, "grep,bm25");
    assert!(!auto_exact.source.contains("vector"));

    let all = search_rows(&project.rem_ok(&["search", "--all", "hybrid needle"]));
    assert_eq!(all.iter().filter(|row| row.id == exact).count(), 1);
    assert_eq!(search_row_by_id(&all, &exact).source, "grep,bm25,vector");
    assert_search_rows_valid(&all);

    let lexical_vector = search_rows(&project.rem_ok(&["search", "--all", "database migration"]));
    assert_eq!(
        search_row_by_id(&lexical_vector, &reordered).source,
        "bm25,vector"
    );

    let vector_only = search_rows(&project.rem_ok(&["search", "--all", "kubernets orchestration"]));
    assert_eq!(
        vector_only.first().map(|row| row.id.as_str()),
        Some(typo.as_str())
    );
    assert_eq!(search_row_by_id(&vector_only, &typo).source, "vector");

    let ids = all
        .iter()
        .map(|row| row.id.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        ids.len(),
        all.len(),
        "hybrid output contained duplicate IDs"
    );
}

#[test]
fn indexed_search_tracks_update_supersede_and_archive_as_active_only() {
    let project = TempProject::new("search-active-lifecycle");
    project.init_rem("local");
    let original = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Retired Search\namberfalcon legacy guidance",
    ]));
    project.rem_ok(&[
        "update",
        &original,
        "# Retired Search\namberfalcon revised guidance",
    ]);
    let replacement = added_id(&project.rem_ok(&[
        "supersede",
        &original,
        "# Current Search\nzephyrquartz replacement guidance",
    ]));

    for mode in ["--grep", "--bm25", "--vector", "--all"] {
        let old = project.rem_ok(&["search", mode, "amberfalcon"]);
        assert!(
            old.trim().is_empty(),
            "{mode} exposed superseded memory {original}: {old:?}"
        );

        let current = search_rows(&project.rem_ok(&["search", mode, "zephyrquartz"]));
        assert_eq!(current.len(), 1, "unexpected {mode} results: {current:?}");
        assert_eq!(current[0].id, replacement);
        let expected_source = match mode {
            "--grep" => "grep",
            "--bm25" => "bm25",
            "--vector" => "vector",
            "--all" => "grep,bm25,vector",
            _ => unreachable!(),
        };
        assert_eq!(current[0].source, expected_source);
    }

    project.rem_ok(&["delete", &replacement]);
    for mode in ["--grep", "--bm25", "--vector", "--all"] {
        let archived = project.rem_ok(&["search", mode, "zephyrquartz"]);
        assert!(archived.trim().is_empty(), "{mode} exposed archived memory");
    }
    assert_git_clean(&project);
}

#[test]
fn every_search_mode_uses_the_canonical_duplicate_winner() {
    let project = TempProject::new("search-canonical-winner");
    project.init_rem("local");
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Canonical Search\nopalbadger canonical body",
    ]));
    let canonical_path = project.vault.join(format!("memories/short/{id}.md"));
    let conflict_path = project
        .vault
        .join(format!("memories/short/{id}-sync-conflict.md"));
    let stale = fs::read_to_string(&canonical_path)
        .unwrap()
        .replace("opalbadger", "zqxjvpkm");
    fs::write(&conflict_path, stale).unwrap();
    let rebuilt = project.rem_err(&["rebuild"]);
    assert!(rebuilt.contains("reindex produced 1 diagnostics"));
    assert!(rebuilt.contains("duplicate memory id"));

    for (mode, expected_source) in [
        ("--grep", "grep"),
        ("--bm25", "bm25"),
        ("--vector", "vector"),
        ("--all", "grep,bm25,vector"),
    ] {
        let fresh = search_rows(&project.rem_ok(&["search", mode, "opalbadger"]));
        assert_eq!(fresh.len(), 1, "unexpected {mode} winner rows: {fresh:?}");
        assert_eq!(fresh[0].id, id);
        assert_eq!(fresh[0].source, expected_source);
        assert_eq!(Path::new(&fresh[0].path), canonical_path);

        let stale = project.rem_ok(&["search", mode, "zqxjvpkm"]);
        assert!(
            stale.trim().is_empty(),
            "{mode} searched the stale conflict copy: {stale:?}"
        );
    }
}

#[test]
fn search_mode_options_are_mutually_exclusive() {
    let project = TempProject::new("search-mode-conflicts");
    for args in [
        &["search", "--grep", "--bm25", "needle"][..],
        &["search", "--mode", "vector", "--all", "needle"][..],
    ] {
        let error = project.rem_err(args);
        assert!(
            error.contains("cannot be used with"),
            "unexpected error: {error}"
        );
    }
}

#[test]
fn explicit_vector_requires_an_index_while_all_degrades_to_grep() {
    let project = TempProject::new("vector-missing-index");
    project.init_rem("local");
    let id = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Missing Vector Cache\nmissingcachetoken remains searchable",
    ]));
    fs::remove_file(project.vault.join(".rem/cache/index.sqlite")).unwrap();

    let vector = project.rem_err(&["search", "--vector", "missingcachetoken"]);
    assert!(vector.contains("index"));
    assert!(vector.contains("rem rebuild"));

    let all = project.rem(&["search", "--all", "missingcachetoken"]);
    assert!(all.status.success());
    let rows = search_rows(&String::from_utf8(all.stdout).unwrap());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].source, "grep");
    assert!(String::from_utf8_lossy(&all.stderr).contains("rem rebuild"));
}

#[test]
fn bm25_and_vector_limit_identical_ties_by_id() {
    let project = TempProject::new("search-top-fifty");
    project.init_rem("local");
    for index in 0..55 {
        let id = format!("bulk-{index:03}");
        write_memory_fixture(
            &project.vault.join(format!("memories/short/{id}.md")),
            &id,
            "active",
            "# Bulk Tie\nbulkneedle identical ranking payload",
        );
    }
    project.rem_ok(&["rebuild"]);
    let expected = (0..50)
        .map(|index| format!("bulk-{index:03}"))
        .collect::<Vec<_>>();

    for mode in ["--bm25", "--vector"] {
        let rows = search_rows(&project.rem_ok(&["search", mode, "bulkneedle"]));
        assert_eq!(rows.len(), 50, "{mode} did not enforce top-50");
        assert_eq!(
            rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
            expected,
            "{mode} tie order was not deterministic by ID"
        );
        assert_search_rows_valid(&rows);
    }
}

#[test]
fn relative_profile_roots_are_stored_as_absolute_paths() {
    let project = TempProject::new("relative-root");
    let work = project.root.join("work");
    let elsewhere = project.root.join("elsewhere");
    let relative_vault = work.join("rel-vault");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&elsewhere).unwrap();
    TempProject::init_git_repo(&relative_vault);

    project.rem_ok_in(
        &["init", "--root", "rel-vault", "--storage", "local"],
        &work,
    );
    project.rem_ok_in(
        &["add", "--short", "# Relative\nroot stays stable"],
        &elsewhere,
    );

    let shown = project.rem_ok_in(&["profile", "show"], &elsewhere);
    assert!(shown.contains(path_str(&relative_vault)));

    let listed = project.rem_ok_in(&["list"], &elsewhere);
    assert!(listed.contains("Relative"));
}

#[test]
fn default_search_config_is_honored() {
    let project = TempProject::new("default-search");
    project.init_rem("local");
    project.rem_ok(&["add", "--short", "# Config Mode\nneedle-config-mode"]);
    project.rem_ok(&["rebuild"]);
    project.rem_ok(&["config", "set", "default-search", "bm25"]);

    let output = project.rem_ok(&["search", "needle-config-mode"]);
    assert!(output.contains("\tbm25\t"));
    assert!(!output.contains("\tgrep,bm25\t"));

    project.rem_ok(&["config", "set", "default-search", "vector"]);
    let output = project.rem_ok(&["search", "needle-config-mode"]);
    let rows = search_rows(&output);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, "vector");

    let error = project.rem_err(&["config", "set", "default-search", "nonsense"]);
    assert!(error.contains("invalid search mode"));
}

#[test]
fn mutations_rebuild_index_cache_transactionally() {
    let project = TempProject::new("transactional-index");
    project.init_rem("local");
    let added = project.rem_ok(&["add", "--short", "# Cache\nneedle-transactional-cache"]);
    let id = added.split_whitespace().last().unwrap().to_string();
    assert!(project.vault.join(".rem/cache/index.sqlite").is_file());

    project.rem_ok(&["delete", &id, "--hard", "--approve-hard-delete", &id]);
    assert!(project.vault.join(".rem/cache/index.sqlite").is_file());

    let bm25 = project.rem_ok(&["search", "--bm25", "needle-transactional-cache"]);
    assert!(bm25.trim().is_empty());

    let grep = project.rem_ok(&["search", "--grep", "needle-transactional-cache"]);
    assert!(grep.trim().is_empty());
    assert_git_clean(&project);
}

#[test]
fn auto_search_and_doctor_degrade_when_index_is_corrupt() {
    let project = TempProject::new("corrupt-index");
    project.init_rem("local");
    let added = project.rem_ok(&["add", "--short", "# Corrupt Index\nneedle-corrupt-index"]);
    let id = added.split_whitespace().last().unwrap().to_string();
    fs::write(
        project.vault.join(".rem/cache/index.sqlite"),
        "not a sqlite db",
    )
    .unwrap();

    let output = project.rem_ok(&["search", "needle-corrupt-index"]);
    assert!(output.contains(&id));
    assert!(output.contains("\tgrep\t"));

    let doctor = project.rem_ok(&["doctor"]);
    assert!(doctor.contains("index is unreadable"));
}

#[test]
fn doctor_detects_missing_and_equal_count_wrong_bm25_rows() {
    let project = TempProject::new("doctor-bm25-integrity");
    project.init_rem("local");
    let first = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# First Indexed Memory\nfirstintegritytoken",
    ]));
    let second = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Second Indexed Memory\nsecondintegritytoken",
    ]));
    project.rem_ok(&["rebuild"]);
    let index_path = project.vault.join(".rem/cache/index.sqlite");

    let conn = rusqlite::Connection::open(&index_path).unwrap();
    assert_eq!(
        conn.execute("DELETE FROM memories_fts WHERE id = ?1", [&first])
            .unwrap(),
        1
    );
    drop(conn);
    assert_doctor_requires_bm25_rebuild(&project.rem_ok(&["doctor"]));

    project.rem_ok(&["rebuild"]);
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    assert_eq!(
        conn.execute("DELETE FROM memories_fts WHERE id = ?1", [&first])
            .unwrap(),
        1
    );
    assert_eq!(
        conn.execute(
            "INSERT INTO memories_fts (id, title, body, tags, scope, kind)
             SELECT id, title, body, tags, scope, kind
             FROM memories_fts WHERE id = ?1",
            [&second],
        )
        .unwrap(),
        1
    );
    let fts_count = conn
        .query_row("SELECT COUNT(*) FROM memories_fts", [], |row| {
            row.get::<_, usize>(0)
        })
        .unwrap();
    assert_eq!(fts_count, 2, "fixture must preserve the expected row count");
    drop(conn);
    assert_doctor_requires_bm25_rebuild(&project.rem_ok(&["doctor"]));
}

#[test]
fn failed_init_does_not_persist_broken_profile() {
    let project = TempProject::new("failed-init");
    let file_root = project.root.join("not-a-directory");
    fs::write(&file_root, "plain file").unwrap();

    let error = project.rem_err(&["init", "--root", path_str(&file_root)]);
    assert!(error.contains("Git working tree"));

    let doctor = project.rem_ok(&["doctor"]);
    assert!(doctor.contains("no profiles configured"));
}

#[test]
fn edit_supports_editor_commands_with_arguments() {
    let project = TempProject::new("editor-args");
    project.init_rem("local");
    let added = project.rem_ok(&["add", "--short", "# Editor\nargument splitting works"]);
    let id = added.split_whitespace().last().unwrap().to_string();
    project.rem_ok(&["config", "set", "editor", "true --ignored"]);

    let edited = project.rem_ok(&["edit", &id]);
    assert!(edited.contains("edited "));
}

#[test]
fn active_memory_stays_searchable_when_archive_duplicate_blocks_rebuild() {
    let project = TempProject::new("active-archive-duplicate");
    project.init_rem("local");
    let added = project.rem_ok(&["add", "--short", "# Active Wins\nneedle-active-wins"]);
    let id = added.split_whitespace().last().unwrap().to_string();
    let active_path = project.vault.join(format!("memories/short/{id}.md"));
    let archive_path = project.vault.join(format!("archive/{id}.md"));
    let archived = fs::read_to_string(&active_path)
        .unwrap()
        .replace("status: active", "status: archived");
    fs::write(archive_path, archived).unwrap();

    let rebuild = project.rem_err(&["rebuild"]);
    assert!(rebuild.contains("reindex produced 1 diagnostics"));
    assert!(rebuild.contains("duplicate memory id"));

    let bm25 = project.rem_ok(&["search", "--bm25", "needle-active-wins"]);
    assert!(bm25.contains(&id));
    assert!(bm25.contains("\tbm25\t"));
}

#[test]
fn exact_id_show_prefers_canonical_file_over_sync_conflict_copy() {
    let project = TempProject::new("exact-id-conflict");
    project.init_rem("local");
    let added = project.rem_ok(&["add", "--short", "# Canonical\nfreshcanonicaltoken"]);
    let id = added.split_whitespace().last().unwrap().to_string();
    let active_path = project.vault.join(format!("memories/short/{id}.md"));
    let conflict_path = project
        .vault
        .join(format!("memories/short/{id}-sync-conflict.md"));
    let conflict = fs::read_to_string(&active_path)
        .unwrap()
        .replace("freshcanonicaltoken", "staleconflicttoken");
    fs::write(conflict_path, conflict).unwrap();

    let shown = project.rem_ok(&["show", &id]);
    assert!(shown.contains("freshcanonicaltoken"));

    let rebuild = project.rem_err(&["rebuild"]);
    assert!(rebuild.contains("reindex produced 1 diagnostics"));
    assert!(rebuild.contains("duplicate memory id"));

    let canonical = project.rem_ok(&["search", "--bm25", "freshcanonicaltoken"]);
    assert!(canonical.contains(&id));

    let conflict = project.rem_ok(&["search", "--bm25", "staleconflicttoken"]);
    assert!(conflict.trim().is_empty());
}

#[test]
fn rem_commit_accepts_or_restores_external_changes_non_interactive() {
    let project = TempProject::new("commit-external");
    project.init_rem("local");

    fs::write(project.vault.join("notes.md"), "# External\ninclude me").unwrap();
    let error = project.rem_err(&["commit", "--non-interactive"]);
    assert!(error.contains("external vault changes detected"));

    let output = project.rem_ok(&["commit", "--non-interactive", "--accept-external"]);
    assert!(output.contains("committed "));
    assert!(project.tracked_files().contains("notes.md"));

    fs::write(project.vault.join("scratch.md"), "# Scratch\nremove me").unwrap();
    let head = project.head();
    let restore_approval = format!("commit:{}", project.vault.display());
    let output = project.rem_ok(&[
        "commit",
        "--non-interactive",
        "--restore-external",
        "--approve-restore-external",
        &restore_approval,
    ]);
    assert!(output.contains("nothing to commit"));
    assert_eq!(project.head(), head);
    assert!(!project.vault.join("scratch.md").exists());
}

#[test]
fn restore_external_revalidates_critical_policy_against_the_restored_baseline() {
    let project = TempProject::new("restore-critical-policy-drift");
    project.init_rem("local");
    let added = project.rem_ok(&[
        "add",
        "--short",
        "--tag",
        "critical",
        "# Critical Restore Drift\ncommitted critical baseline A",
    ]);
    let id = added.split_whitespace().last().unwrap().to_owned();
    let path = project.vault.join(format!("memories/short/{id}.md"));
    let committed = fs::read_to_string(&path).unwrap();
    let untagged = committed.replacen("tags: [critical]", "tags: []", 1);
    assert_ne!(untagged, committed, "fixture did not remove critical tag");
    fs::write(&path, &untagged).unwrap();
    let head_before = project.head();
    let cache_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();
    let restore_approval = format!("update:{id}");

    let error = project.rem_err(&[
        "update",
        "--restore-external",
        "--approve-restore-external",
        &restore_approval,
        &id,
        "# Critical Restore Drift\nmutation without critical approval",
    ]);
    assert!(
        error.contains(&format!("requires --approve-critical update:{id}")),
        "restored critical baseline was not re-authorized: {error}"
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        committed,
        "authorized external restoration did not leave committed critical A"
    );
    assert_eq!(project.head(), head_before);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        cache_before
    );
    assert_git_clean(&project);
    assert_eq!(
        fs::read_dir(project.vault.join(".rem/tx")).unwrap().count(),
        0
    );

    fs::write(&path, &untagged).unwrap();
    let approved = format!("update:{id}");
    let output = project.rem_ok(&[
        "update",
        "--restore-external",
        "--approve-restore-external",
        &restore_approval,
        "--approve-critical",
        &approved,
        &id,
        "# Critical Restore Drift\napproved mutation after restoring A",
    ]);
    assert!(output.contains(&id));
    assert_ne!(project.head(), head_before);
    let updated = fs::read_to_string(&path).unwrap();
    assert!(updated.contains("tags: [critical]"));
    assert!(updated.contains("approved mutation after restoring A"));
    assert_git_clean(&project);
    assert_eq!(
        fs::read_dir(project.vault.join(".rem/tx")).unwrap().count(),
        0
    );
}

#[test]
fn direct_mutation_cannot_commit_an_unrelated_dirty_critical_memory() {
    let project = TempProject::new("mutation-unrelated-critical-external");
    project.init_rem("local");
    let target = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "# Ordinary Target\ndirect noncritical mutation target",
    ]));
    let critical = added_id(&project.rem_ok(&[
        "add",
        "--short",
        "--tag",
        "critical",
        "# Unrelated Critical\ncommitted critical source",
    ]));
    let target_path = project.vault.join(format!("memories/short/{target}.md"));
    let critical_path = project.vault.join(format!("memories/short/{critical}.md"));
    let target_before = fs::read(&target_path).unwrap();
    let mut external_critical = fs::read_to_string(&critical_path).unwrap();
    external_critical.push_str("\nunrelated external critical change\n");
    fs::write(&critical_path, &external_critical).unwrap();
    let head_before = project.head();
    let status_before = project.status_short();

    for approval in [
        None,
        Some(format!("update:{critical}")),
        Some(format!("update:{target}")),
        Some(format!("commit:{critical}")),
    ] {
        let mut args = vec!["update", "--accept-external"];
        if let Some(approval) = approval.as_deref() {
            args.extend(["--approve-critical", approval]);
        }
        args.extend([
            &target,
            "# Ordinary Target\nmust not absorb unrelated critical bytes",
        ]);
        let error = project.rem_err(&args);
        assert!(
            error.contains("rem commit")
                && error.contains(&critical)
                && error.contains(&format!("commit:{critical}")),
            "mutation did not direct critical external state to explicit commit: {error}"
        );
        assert_eq!(project.head(), head_before);
        assert_eq!(project.status_short(), status_before);
        assert_eq!(fs::read(&target_path).unwrap(), target_before);
        assert_eq!(
            fs::read_to_string(&critical_path).unwrap(),
            external_critical
        );
        assert_eq!(
            fs::read_dir(project.vault.join(".rem/tx")).unwrap().count(),
            0
        );
    }

    let commit_approval = format!("commit:{critical}");
    let committed = project.rem_ok(&[
        "commit",
        "--non-interactive",
        "--accept-external",
        "--approve-critical",
        &commit_approval,
    ]);
    assert!(committed.contains("committed "));
    assert!(project.head() != head_before);
    assert_git_clean(&project);
}

#[test]
fn rem_commit_review_can_include_all_external_changes() {
    let project = TempProject::new("commit-review-include");
    project.init_rem("local");

    fs::write(project.vault.join("notes.md"), "# External\ninclude me").unwrap();
    let output = project.rem_ok_with_stdin(&["commit", "--review"], "c\n");

    assert!(output.contains("external Git changes detected"));
    assert!(output.contains("committed "));
    assert!(project.tracked_files().contains("notes.md"));
    assert_git_clean(&project);
}

#[test]
fn rem_commit_review_can_restore_all_external_changes() {
    let project = TempProject::new("commit-review-restore");
    project.init_rem("local");
    let head = project.head();

    fs::write(project.vault.join("scratch.md"), "# Scratch\nremove me").unwrap();
    let output = project.rem_ok_with_stdin(&["commit", "--review"], "r\n");

    assert!(output.contains("external Git changes detected"));
    assert!(output.contains("nothing to commit"));
    assert_eq!(project.head(), head);
    assert!(!project.vault.join("scratch.md").exists());
    assert_git_clean(&project);
}

#[cfg(unix)]
#[test]
fn restore_external_untracked_symlink_removes_link_not_target() {
    let project = TempProject::new("restore-symlink");
    project.init_rem("local");
    let target_dir = project.root.join("outside-target");
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("keep.txt"), "do not delete\n").unwrap();
    std::os::unix::fs::symlink(&target_dir, project.vault.join("linked-dir")).unwrap();

    let restore_approval = format!("commit:{}", project.vault.display());
    let output = project.rem_ok(&[
        "commit",
        "--non-interactive",
        "--restore-external",
        "--approve-restore-external",
        &restore_approval,
    ]);

    assert!(output.contains("nothing to commit"));
    assert!(fs::symlink_metadata(project.vault.join("linked-dir")).is_err());
    assert_eq!(
        fs::read_to_string(target_dir.join("keep.txt")).unwrap(),
        "do not delete\n"
    );
    assert_git_clean(&project);
}

#[test]
fn rem_commit_review_pick_can_include_or_restore_each_file() {
    let project = TempProject::new("commit-review-pick");
    project.init_rem("local");

    fs::write(project.vault.join("a-include.md"), "# Include\nkeep me").unwrap();
    fs::write(project.vault.join("b-restore.md"), "# Restore\ndrop me").unwrap();
    let output = project.rem_ok_with_stdin(&["commit", "--review"], "p\ni\nr\n");

    assert!(output.contains("a-include.md"));
    assert!(output.contains("b-restore.md"));
    assert!(project.tracked_files().contains("a-include.md"));
    assert!(!project.vault.join("b-restore.md").exists());
    assert_git_clean(&project);
}

#[test]
fn rem_commit_review_restore_all_resets_tracked_modified_deleted_and_staged_added() {
    let project = TempProject::new("commit-review-restore-tracked");
    project.init_rem("local");
    let head = project.head();

    let tracked = project.vault.join("tracked.md");
    fs::write(&tracked, "original\n").unwrap();
    project.git_commit_all("add tracked fixture");
    let deleted = project.vault.join("delete-me.md");
    fs::write(&deleted, "delete me\n").unwrap();
    project.git_commit_all("add delete fixture");
    let head_after_fixture = project.head();

    fs::write(&tracked, "modified\n").unwrap();
    fs::remove_file(&deleted).unwrap();
    let staged_added = project.vault.join("staged-added.md");
    fs::write(&staged_added, "staged\n").unwrap();
    project.git_ok(&["add", "staged-added.md"]);

    let output = project.rem_ok_with_stdin(&["commit", "--review"], "r\n");

    assert!(output.contains("external Git changes detected"));
    assert!(output.contains("nothing to commit"));
    assert_ne!(head, head_after_fixture);
    assert_eq!(project.head(), head_after_fixture);
    assert_eq!(fs::read_to_string(&tracked).unwrap(), "original\n");
    assert!(!staged_added.exists());
    assert_eq!(fs::read_to_string(&deleted).unwrap(), "delete me\n");
    assert_git_clean(&project);
}

#[test]
fn rem_commit_review_restore_all_resets_staged_rename() {
    let project = TempProject::new("commit-review-restore-rename");
    project.init_rem("local");

    let old_path = project.vault.join("old-name.md");
    let new_path = project.vault.join("new-name.md");
    fs::write(&old_path, "# Old\nrename fixture").unwrap();
    project.git_commit_all("add rename fixture");
    let head = project.head();
    project.git_ok(&["mv", "old-name.md", "new-name.md"]);

    let output = project.rem_ok_with_stdin(&["commit", "--review"], "r\n");

    assert!(output.contains("renamed:"));
    assert!(output.contains("old-name.md -> new-name.md"));
    assert!(output.contains("nothing to commit"));
    assert_eq!(project.head(), head);
    assert!(old_path.exists());
    assert!(!new_path.exists());
    assert_git_clean(&project);
}

#[test]
fn rem_commit_review_abort_leaves_external_changes_untouched() {
    let project = TempProject::new("commit-review-abort");
    project.init_rem("local");
    let head = project.head();

    let scratch = project.vault.join("scratch.md");
    fs::write(&scratch, "# Scratch\nkeep pending").unwrap();
    let output = project.rem_with_stdin(&["commit", "--review"], "a\n");

    assert!(
        !output.status.success(),
        "review abort unexpectedly succeeded\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("external Git changes detected"));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("aborted due to external vault changes")
    );
    assert_eq!(project.head(), head);
    assert!(scratch.exists());
    assert!(project.status_short().contains("scratch.md"));
}

#[test]
fn rem_commit_review_diff_then_include_shows_untracked_preview() {
    let project = TempProject::new("commit-review-diff");
    project.init_rem("local");

    fs::write(project.vault.join("preview.md"), "# Preview\nshow me").unwrap();
    let output = project.rem_ok_with_stdin(&["--color", "always", "commit", "--review"], "d\nc\n");

    assert!(output.contains("diff -- preview.md"));
    assert!(output.contains("+++ preview.md"));
    assert!(output.contains("+# Preview"));
    assert!(output.contains("\u{1b}[32m+# Preview\u{1b}[0m"));
    assert!(output.contains("committed"));
    assert!(project.tracked_files().contains("preview.md"));
    assert_git_clean(&project);
}

#[test]
fn rem_commit_review_diff_shows_staged_and_unstaged_hunks() {
    let project = TempProject::new("commit-review-diff-mixed");
    project.init_rem("local");

    let tracked = project.vault.join("tracked.md");
    fs::write(&tracked, "base\n").unwrap();
    project.git_commit_all("add mixed diff fixture");
    fs::write(&tracked, "staged change\n").unwrap();
    project.git_ok(&["add", "tracked.md"]);
    fs::write(&tracked, "unstaged change\n").unwrap();

    let output = project.rem_ok_with_stdin(&["commit", "--review"], "d\nr\n");

    assert!(output.contains("diff -- tracked.md"));
    assert!(output.contains("+staged change"));
    assert!(output.contains("+unstaged change"));
    assert_git_clean(&project);
}

#[test]
fn rem_commit_review_requires_choice_input() {
    let project = TempProject::new("commit-review-eof");
    project.init_rem("local");

    fs::write(project.vault.join("pending.md"), "# Pending\nneeds choice").unwrap();
    let output = project.rem_with_stdin(&["commit", "--review"], "");

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("interactive review input ended before a choice was made")
    );
    assert!(project.vault.join("pending.md").exists());
}

#[test]
fn unmerged_git_conflicts_block_rem_commit_even_with_accept_external() {
    let project = TempProject::new("unmerged-block");
    project.init_rem("local");
    project.create_unmerged_conflict();

    let error = project.rem_err(&["commit", "--non-interactive", "--accept-external"]);
    assert!(error.contains("unmerged Git conflict detected"));
    assert!(error.contains("conflict.md"));
}

#[test]
fn unmerged_git_conflicts_block_dry_run_before_reindex() {
    let project = TempProject::new("unmerged-dry-run");
    project.init_rem("local");
    project.create_unmerged_conflict();

    let error = project.rem_err(&["commit", "--dry-run"]);
    assert!(error.contains("unmerged Git conflict detected"));
    assert!(error.contains("conflict.md"));
}

#[test]
fn unmerged_git_conflicts_block_mutations_before_writing_memory() {
    let project = TempProject::new("unmerged-mutation");
    project.init_rem("local");
    project.create_unmerged_conflict();

    let error = project.rem_err(&[
        "add",
        "--short",
        "--accept-external",
        "# Should Not Write\nblocked by merge conflict",
    ]);
    assert!(error.contains("unmerged Git conflict detected"));
    assert!(error.contains("conflict.md"));
    assert!(!memory_files_contain(&project.vault, "Should Not Write"));
}

#[test]
fn mutation_external_changes_require_explicit_policy_non_interactive() {
    let project = TempProject::new("mutation-external");
    project.init_rem("local");

    fs::create_dir_all(project.vault.join("attachments")).unwrap();
    fs::write(
        project.vault.join("attachments/image.txt"),
        "external asset",
    )
    .unwrap();
    let error = project.rem_err(&["add", "--short", "# Blocked\nno policy"]);
    assert!(error.contains("external vault changes detected"));

    let added = project.rem_ok(&[
        "add",
        "--short",
        "--accept-external",
        "# Accepted\nexternal asset included",
    ]);
    let id = added.split_whitespace().last().unwrap();
    assert!(project.tracked_files().contains("attachments/image.txt"));
    assert!(
        project
            .tracked_files()
            .contains(&format!("memories/short/{id}.md"))
    );
}

#[test]
fn invalid_external_memory_is_rejected_before_mutation() {
    let project = TempProject::new("reindex-rollback");
    project.init_rem("local");
    let head = project.head();
    fs::write(
        project.vault.join("memories/short/bad.md"),
        "this is not a rem memory",
    )
    .unwrap();

    let error = project.rem_err(&[
        "add",
        "--short",
        "--accept-external",
        "# Should Roll Back\nthis must not survive",
    ]);
    assert!(
        error.contains("failed to parse externally changed memory memories/short/bad.md"),
        "{error}"
    );
    assert_eq!(project.head(), head);
    assert_eq!(memory_file_count(&project.vault), 1);
    assert!(!memory_files_contain(&project.vault, "Should Roll Back"));
    assert!(project.vault.join("memories/short/bad.md").exists());
}

#[test]
fn git_commit_failure_rolls_back_markdown_and_index() {
    let project = TempProject::new("git-rollback");
    project.init_rem("local");
    let head = project.head();
    let index_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();

    let hook = project.vault.join(".git/hooks/pre-commit");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(&hook).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&hook, permissions).unwrap();
    }

    let error = project.rem_err(&["add", "--short", "# Fails Commit\nrollback me"]);
    assert!(error.contains("git commit failed"));
    assert_eq!(project.head(), head);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before
    );
    assert_eq!(memory_file_count(&project.vault), 0);
    assert_git_clean(&project);
}

#[cfg(unix)]
#[test]
fn successful_hook_worktree_mutation_preserves_external_bytes_in_recovery_conflict() {
    let project = TempProject::new("git-hook-dirty-rollback");
    project.init_rem("local");
    let head = project.head();
    let index_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();

    let hook = project.vault.join(".git/hooks/pre-commit");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf 'hook mutation\\n' > hook-output.md\nexit 0\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&hook).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&hook, permissions).unwrap();

    let error = project.rem_err(&["add", "--short", "# Hook mutation\nrollback all state"]);
    assert!(error.contains("recovery conflict"), "{error}");
    assert!(error.contains("hook-output.md"), "{error}");
    assert_eq!(project.head(), head);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before
    );
    assert_eq!(memory_file_count(&project.vault), 0);
    assert_eq!(
        fs::read(project.vault.join("hook-output.md")).unwrap(),
        b"hook mutation\n"
    );
    assert_single_recovery_conflict(&project, "hook-output.md", b"hook mutation\n");
}

#[cfg(unix)]
#[test]
fn successful_hook_staged_tree_injection_preserves_external_bytes_and_staging() {
    let project = TempProject::new("git-hook-staged-tree-rollback");
    project.init_rem("local");
    let head = project.head();
    let index_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();

    let hook = project.vault.join(".git/hooks/pre-commit");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf 'staged hook injection\\n' > hook-staged.md\ngit add -- hook-staged.md\ngit write-tree > .git/rem-staged-hook-tree\nexit 0\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&hook).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&hook, permissions).unwrap();

    let error = project.rem_err(&[
        "add",
        "--short",
        "# Hook staged tree mutation\nrollback the forged commit",
    ]);
    assert!(
        error.contains("recovery conflict"),
        "unexpected error: {error}"
    );
    assert!(error.contains("hook-staged.md"), "{error}");
    assert_eq!(project.head(), head);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before
    );
    assert_eq!(memory_file_count(&project.vault), 0);
    assert_eq!(
        fs::read(project.vault.join("hook-staged.md")).unwrap(),
        b"staged hook injection\n"
    );
    assert_eq!(
        project.git_ok(&["show", ":hook-staged.md"]),
        "staged hook injection\n",
        "rollback overwrote the external hook's staged bytes"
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
    assert_eq!(staged.len(), 2, "unexpected staged paths: {staged:?}");
    assert!(staged.iter().any(|path| path == "hook-staged.md"));
    let transaction_path = staged
        .iter()
        .find(|path| path.starts_with("memories/short/") && path.ends_with(".md"))
        .expect("transaction-staged memory disappeared from divergent index");
    assert!(
        project
            .git_ok(&["show", &format!(":{transaction_path}")])
            .contains("rollback the forged commit")
    );
    assert_single_recovery_conflict(&project, "hook-staged.md", b"staged hook injection\n");
}

#[cfg(unix)]
#[test]
fn post_commit_hook_external_descendant_is_never_reset_or_finalized_by_rem() {
    let project = TempProject::new("git-post-commit-topology-rollback");
    project.init_rem("local");
    let head_before = project.head();
    let index_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();

    let hook = project.vault.join(".git/hooks/post-commit");
    fs::write(
        &hook,
        "#!/bin/sh\n\
guard=\"$(git rev-parse --git-path rem-post-commit-guard)\"\n\
marker=\"$(git rev-parse --git-path rem-post-commit-extra-head)\"\n\
if test -f \"$guard\"; then\n\
  exit 0\n\
fi\n\
: > \"$guard\"\n\
printf 'post-commit topology mutation\\n' > post-commit-extra.md\n\
git add -- post-commit-extra.md\n\
git -c user.name=rem-hook -c user.email=rem-hook@example.invalid \\\n  commit -m 'hook: inject extra commit'\n\
hook_status=$?\n\
if test \"$hook_status\" -eq 0; then\n\
  git rev-parse HEAD > \"$marker\"\n\
fi\n\
rm -f \"$guard\"\n\
exit \"$hook_status\"\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&hook).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&hook, permissions).unwrap();

    let error = project.rem_err(&[
        "add",
        "--short",
        "# Hook topology mutation\nrollback every transaction artifact",
    ]);
    assert!(
        error.contains("Git hooks changed the commit or commit topology")
            || error.contains("HEAD")
            || error.contains("refusing"),
        "unexpected error: {error}"
    );

    let injected_commit =
        fs::read_to_string(project.vault.join(".git/rem-post-commit-extra-head")).unwrap();
    let injected_commit = injected_commit.trim().to_owned();
    assert_ne!(injected_commit, head_before);
    assert!(
        TempProject::git_in(
            &["cat-file", "-e", &format!("{injected_commit}^{{commit}}")],
            &project.vault,
        )
        .status
        .success(),
        "post-commit hook did not leave evidence of its injected commit"
    );

    assert_eq!(
        project.head(),
        injected_commit,
        "rem reset an external HEAD"
    );
    assert_ne!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before,
        "rem restored cache while refusing an unknown HEAD"
    );
    assert_eq!(memory_file_count(&project.vault), 1);
    assert_eq!(
        fs::read(project.vault.join("post-commit-extra.md")).unwrap(),
        b"post-commit topology mutation\n"
    );
    assert!(project.tracked_files().contains("post-commit-extra.md"));
    assert_eq!(
        project.git_ok(&["write-tree"]).trim(),
        project.git_ok(&["rev-parse", "HEAD^{tree}"]).trim(),
        "rem rewrote the external commit's Git index"
    );
    assert_git_clean(&project);

    let journals = fs::read_dir(project.vault.join(".rem/tx"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    assert_eq!(journals.len(), 1, "unknown HEAD must retain its journal");
    let journal = fs::read_to_string(journals[0].join("journal.toml")).unwrap();
    assert!(!journal.contains("phase = \"committed\""));
    assert!(!project.vault.join(".rem/tx/active.lock").exists());

    let cache_before_recovery = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();
    let recovery = project.rem_err(&["recover"]);
    assert!(
        recovery.contains("not the exact in-flight commit")
            || recovery.contains("HEAD")
            || recovery.contains("refusing"),
        "unexpected recovery error: {recovery}"
    );
    assert_eq!(
        project.head(),
        injected_commit,
        "recovery reset external HEAD"
    );
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        cache_before_recovery
    );
    assert_eq!(
        fs::read(project.vault.join("post-commit-extra.md")).unwrap(),
        b"post-commit topology mutation\n"
    );
}

#[cfg(unix)]
#[test]
fn successful_hook_mutation_during_initial_commit_preserves_external_file_and_unborn_head() {
    let project = TempProject::new("git-hook-unborn-rollback");
    project.init_git_vault();
    let hook = project.vault.join(".git/hooks/pre-commit");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf 'hook mutation\\n' > hook-output.md\nexit 0\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&hook).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&hook, permissions).unwrap();

    let error = project.rem_err(&[
        "init",
        "--root",
        path_str(&project.vault),
        "--storage",
        "local",
    ]);
    assert!(error.contains("recovery conflict"), "{error}");
    assert!(error.contains("hook-output.md"), "{error}");
    assert!(
        !TempProject::git_in(&["rev-parse", "--verify", "HEAD"], &project.vault)
            .status
            .success()
    );
    assert_eq!(
        fs::read(project.vault.join("hook-output.md")).unwrap(),
        b"hook mutation\n"
    );
    assert!(!project.vault.join(".gitignore").exists());
    assert_single_recovery_conflict(&project, "hook-output.md", b"hook mutation\n");
    assert!(
        project
            .rem_ok(&["doctor"])
            .contains("no profiles configured")
    );
}

#[test]
fn git_commit_failure_restores_preexisting_staged_changes() {
    let project = TempProject::new("git-rollback-staging");
    project.init_rem("local");

    let tracked = project.vault.join("external.md");
    fs::write(&tracked, "original\n").unwrap();
    project.git_commit_all("add external fixture");
    let head = project.head();

    fs::write(&tracked, "staged external\n").unwrap();
    project.git_ok(&["add", "external.md"]);
    fs::write(&tracked, "unstaged external\n").unwrap();

    let hook = project.vault.join(".git/hooks/pre-commit");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(&hook).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&hook, permissions).unwrap();
    }

    let error = project.rem_err(&[
        "add",
        "--short",
        "--accept-external",
        "# Fails Commit\nrollback memory only",
    ]);
    assert!(error.contains("git commit failed"));
    assert_eq!(project.head(), head);
    assert_eq!(memory_file_count(&project.vault), 0);

    let staged_names = project.git_ok(&["diff", "--cached", "--name-only"]);
    assert_eq!(staged_names.trim(), "external.md");
    let staged_diff = project.git_ok(&["diff", "--cached", "--", "external.md"]);
    assert!(staged_diff.contains("+staged external"));
    let worktree_diff = project.git_ok(&["diff", "--", "external.md"]);
    assert!(worktree_diff.contains("+unstaged external"));
    assert!(project.status_short().contains("MM external.md"));
}

#[test]
fn cache_and_tx_never_enter_git_commit() {
    let project = TempProject::new("excluded-paths");
    project.init_rem("local");
    project.rem_ok(&["add", "--short", "# Excluded\ncache and tx stay local"]);
    fs::create_dir_all(project.vault.join(".rem/tx/manual")).unwrap();
    fs::write(project.vault.join(".rem/tx/manual/journal"), "leftover").unwrap();

    let tracked = project.tracked_files();
    assert!(!tracked.contains(".rem/cache"));
    assert!(!tracked.contains(".rem/tx"));
}

#[test]
fn stale_transaction_journal_reported_by_doctor_and_commit() {
    let project = TempProject::new("stale-tx");
    project.init_rem("local");
    fs::create_dir_all(project.vault.join(".rem/tx/stale")).unwrap();
    fs::write(project.vault.join(".rem/tx/stale/journal"), "stale").unwrap();

    let doctor = project.rem_ok(&["doctor"]);
    assert!(doctor.contains("pending transaction journal"));

    let error = project.rem_err(&["commit", "--non-interactive", "--accept-external"]);
    assert!(error.contains("transaction recovery pending"));
}

#[test]
fn semantic_fact_directives_support_current_historical_and_source_queries() {
    let project = TempProject::new("semantic-facts");
    project.init_rem("local");

    let added = project.rem_ok(&[
        "add",
        "--long",
        "--kind",
        "preference",
        "# Brand Preference\nUser changed running shoe preference after Adidas broke.\n@fact User | PREFERS | Adidas | valid_from=2025-01-10 | valid_to=2025-04-02 | confidence=0.8\n@fact User | PREFERS | Puma | valid_from=2025-04-02 | confidence=0.9",
    ]);
    let id = added.split_whitespace().last().unwrap().to_string();

    let current = project.rem_ok(&["facts", "--entity", "User"]);
    assert!(current.contains("PREFERS"));
    assert!(current.contains("Puma"));
    assert!(!current.contains("Adidas"));
    assert!(current.contains(&id));

    let historical = project.rem_ok(&["facts", "--entity", "User", "--at", "2025-02-01"]);
    assert!(historical.contains("Adidas"));
    assert!(!historical.contains("Puma"));

    let all = project.rem_ok(&["facts", "--entity", "User", "--all"]);
    assert!(all.contains("Adidas"));
    assert!(all.contains("Puma"));

    let source = project.rem_ok(&["facts", "--entity", "Puma", "--source"]);
    assert!(source.contains("episode-"));
    assert!(source.contains("memories/long/"));
    assert!(source.contains("User changed running shoe preference"));

    let rebuild = project.rem_ok(&["rebuild"]);
    assert!(rebuild.contains("semantic_entities=3"));
    assert!(rebuild.contains("semantic_episodes=1"));
    assert!(rebuild.contains("semantic_facts=2"));

    let doctor = project.rem_ok(&["doctor"]);
    assert!(doctor.contains("semantic cache ready entities=3 episodes=1 facts=2"));
    assert_git_clean(&project);
}

#[test]
fn semantic_conflict_core_is_deterministic_non_blocking_and_rebuildable() {
    let project = TempProject::new("semantic-conflict-core");
    project.init_rem("local");

    let old_preference = project.rem_ok(&[
        "add",
        "--long",
        "# Old editor\n@fact User | PREFERS | Vim | valid_from=2020-01-01",
    ]);
    let old_preference_id = old_preference
        .split_whitespace()
        .last()
        .unwrap()
        .to_string();
    let new_preference = project.rem_ok(&[
        "add",
        "--long",
        "# New editor\n@fact User | PREFERS | Helix | valid_from=2021-01-01",
    ]);
    let new_preference_id = new_preference
        .split_whitespace()
        .last()
        .unwrap()
        .to_string();
    let duplicate_body = "# Duplicate note\nidentical active content";
    let duplicate = project.rem_ok(&["add", duplicate_body]);
    let duplicate_id = duplicate.split_whitespace().last().unwrap().to_string();
    let second_duplicate = project.rem_ok(&["add", duplicate_body]);
    let second_duplicate_id = second_duplicate
        .split_whitespace()
        .last()
        .unwrap()
        .to_string();

    let rebuild = project.rem_ok(&["rebuild"]);
    assert!(rebuild.contains("diagnostics=0"));
    assert!(rebuild.contains("semantic_conflicts=2"));
    assert_git_clean(&project);

    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let conflict_rows = |path: &Path| {
        let conn = rusqlite::Connection::open(path).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, kind, scope, subject, relation, member_count
                 FROM semantic_conflicts ORDER BY kind, id",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    };
    let before = conflict_rows(&index_path);
    assert_eq!(before.len(), 2);
    assert_eq!(before[0].1, "exact-active-duplicate");
    assert_eq!(before[0].2, "user");
    assert_eq!(before[0].3, None);
    assert_eq!(before[0].4, None);
    assert_eq!(before[0].5, 2);
    assert_eq!(before[1].1, "exclusive-current-conflict");
    assert_eq!(before[1].2, "user");
    assert_eq!(before[1].3.as_deref(), Some("User"));
    assert_eq!(before[1].4.as_deref(), Some("PREFERS"));
    assert_eq!(before[1].5, 2);

    let conn = rusqlite::Connection::open(&index_path).unwrap();
    let duplicate_evidence_count = conn
        .query_row(
            "SELECT COUNT(*) FROM semantic_conflict_members WHERE fact_id IS NULL",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(duplicate_evidence_count, 2);
    let fact_evidence = conn
        .prepare(
            "SELECT memory_id, object_value, fact_id, memory_path, excerpt
             FROM semantic_conflict_members
             WHERE object_value IS NOT NULL
             ORDER BY memory_id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(fact_evidence.len(), 2);
    assert!(fact_evidence.iter().any(|row| {
        row.0 == old_preference_id
            && row.1 == "Vim"
            && row.2.starts_with("fact-")
            && row.3.contains("memories/long/")
            && row.4.contains("Old editor")
    }));
    assert!(fact_evidence.iter().any(|row| {
        row.0 == new_preference_id && row.1 == "Helix" && row.4.contains("New editor")
    }));
    drop(conn);

    project.rem_ok(&["rebuild"]);
    assert_eq!(conflict_rows(&index_path), before);

    project.rem_ok(&[
        "update",
        &old_preference_id,
        "# Old editor\n@fact User | PREFERS | Vim | valid_from=2020-01-01 | valid_to=2021-01-01",
    ]);
    let after_temporal_resolution = conflict_rows(&index_path);
    assert_eq!(after_temporal_resolution.len(), 1);
    assert_eq!(after_temporal_resolution[0].1, "exact-active-duplicate");

    project.rem_ok(&[
        "update",
        &duplicate_id,
        "# Unique note\nconflict source removed",
    ]);
    assert!(conflict_rows(&index_path).is_empty());
    assert_ne!(duplicate_id, second_duplicate_id);
    assert_git_clean(&project);
}

#[test]
fn conflict_list_show_filters_alias_and_doctor_are_actionable() {
    let project = TempProject::new("conflict-read-workflow");
    project.init_rem("local");

    project.rem_ok(&[
        "add",
        "--long",
        "# Editor A\n@fact User | PREFERS | Vim | valid_from=2020-01-01",
    ]);
    project.rem_ok(&[
        "add",
        "--long",
        "# Editor B\n@fact User | PREFERS | Helix | valid_from=2021-01-01",
    ]);
    project.rem_ok(&["add", "# Duplicate\nsame body"]);
    project.rem_ok(&["add", "# Duplicate\nsame body"]);

    let listed = project.rem_ok(&["conflict", "list"]);
    assert_eq!(listed.lines().count(), 2);
    let duplicate_id = conflict_id_for_kind(&listed, "exact-active-duplicate");
    let semantic_id = conflict_id_for_kind(&listed, "exclusive-current-conflict");
    assert_eq!(project.rem_ok(&["conflicts", "list"]), listed);

    let duplicate_only =
        project.rem_ok(&["conflict", "list", "--kind", "duplicate", "--scope", "user"]);
    assert!(duplicate_only.contains(&duplicate_id));
    assert!(!duplicate_only.contains(&semantic_id));

    let shown = project.rem_ok(&["conflict", "show", &semantic_id[..semantic_id.len() - 2]]);
    assert!(shown.contains(&format!("id: {semantic_id}")));
    assert!(shown.contains("kind: exclusive-current-conflict"));
    assert!(shown.contains("subject: User"));
    assert!(shown.contains("relation: PREFERS"));
    assert!(shown.contains("fact_id: fact-"));
    assert!(shown.contains("object: Vim"));
    assert!(shown.contains("object: Helix"));
    assert!(shown.contains("memory_path:"));

    let ambiguous = project.rem_err(&["conflict", "show", "conflict-"]);
    assert!(ambiguous.contains("ambiguous across 2 conflicts"));

    let doctor = project.rem_ok(&["doctor"]);
    assert!(doctor.contains("semantic conflicts pending: 2"));
    assert!(doctor.contains("rem conflict list"));

    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    conn.execute_batch(
        "DROP TABLE semantic_conflict_members;
         DROP TABLE semantic_conflicts;",
    )
    .unwrap();
    drop(conn);
    let missing_schema = project.rem_err(&["conflict", "list"]);
    assert!(missing_schema.contains("semantic conflict cache schema missing"));
    assert!(missing_schema.contains("rem rebuild"));
    let doctor = project.rem_ok(&["doctor"]);
    assert!(doctor.contains("semantic conflict cache schema missing"));

    project.rem_ok(&["rebuild"]);
    assert_eq!(project.rem_ok(&["conflict", "list"]), listed);

    let conn = rusqlite::Connection::open(&index_path).unwrap();
    conn.execute(
        "UPDATE semantic_conflicts SET member_count = 99 WHERE id = ?1",
        [&duplicate_id],
    )
    .unwrap();
    drop(conn);
    let corrupt = project.rem_err(&["conflict", "list"]);
    assert!(corrupt.contains("declares 99 members but stores 2"));
    let doctor = project.rem_ok(&["doctor"]);
    assert!(doctor.contains("semantic conflict cache is unreadable"));
    assert!(doctor.contains("rem rebuild"));
    project.rem_ok(&["rebuild"]);
    assert_eq!(project.rem_ok(&["conflict", "list"]), listed);

    fs::remove_file(&index_path).unwrap();
    let missing = project.rem_err(&["conflict", "list"]);
    assert!(missing.contains("semantic conflict index missing"));
    assert!(missing.contains("rem rebuild"));
    assert!(project.rem_ok(&["doctor"]).contains("index missing"));
    project.rem_ok(&["rebuild"]);
    assert_git_clean(&project);
}

#[test]
fn conflict_batch_queue_is_non_blocking_and_stales_when_evidence_changes() {
    let project = TempProject::new("conflict-batch-queue");
    project.init_rem("local");
    let first = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Editor A\n@fact User | PREFERS | Vim | valid_from=2020-01-01",
    ]));
    let second = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Editor B\n@fact User | PREFERS | Helix | valid_from=2021-01-01",
    ]));
    let listed = project.rem_ok(&["conflict", "list"]);
    let conflict_id = conflict_id_for_kind(&listed, "exclusive-current-conflict");
    assert!(listed.contains(&format!("{conflict_id}\topen\t")));

    let batch_id = create_open_conflict_batch(&project);
    let batch_item = project
        .vault
        .join("conflicts/batches")
        .join(&batch_id)
        .join("items")
        .join(format!("{conflict_id}.md"));
    let queued = fs::read_to_string(&batch_item).unwrap();
    assert!(queued.contains("decision: null"));
    assert!(queued.contains("human_decided_by: null"));
    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    assert!(status.contains("state: draft"));
    assert!(status.contains("ready: false"));
    assert!(status.contains("unreviewed"));
    let unready = project.rem_err(&["conflict", "batch", "plan", &batch_id]);
    assert!(unready.contains("has no human decision"));
    assert!(unready.contains("is not ready"));
    let non_tty = project.rem_err(&["conflict", "batch", "review", &batch_id]);
    assert!(non_tty.contains("requires an interactive terminal"));
    assert!(project.rem_ok(&["show", &first]).contains("status: active"));
    assert!(
        project
            .rem_ok(&["show", &second])
            .contains("status: active")
    );
    assert!(project.rem_ok(&["conflict", "list"]).contains(&conflict_id));

    project.rem_ok(&[
        "add",
        "--long",
        "# Editor C\n@fact User | PREFERS | Emacs | valid_from=2022-01-01",
    ]);
    let stale = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    assert!(stale.contains("stale"));
    let stale_plan = project.rem_err(&["conflict", "batch", "plan", &batch_id]);
    assert!(stale_plan.contains("evidence changed"));
    assert!(stale_plan.contains("batch") && stale_plan.contains("stale"));
    assert!(project.rem_ok(&["show", &first]).contains("status: active"));
    assert!(
        project
            .rem_ok(&["show", &second])
            .contains("status: active")
    );
    assert_git_clean(&project);
}

#[test]
fn non_tty_resolution_cannot_bypass_batch_review() {
    let project = TempProject::new("non-tty-resolve");
    project.init_rem("local");
    let kept = added_id(&project.rem_ok(&["add", "# Same\nintentional duplicate"]));
    let archived = added_id(&project.rem_ok(&["add", "# Same\nintentional duplicate"]));
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    let head = project.head();
    let rejected = project.rem_err(&["conflict", "resolve", &conflict_id, "--keep", &kept]);
    assert!(rejected.contains("conflict resolve requires an interactive terminal"));
    assert_eq!(project.head(), head);
    assert!(project.rem_ok(&["conflict", "list"]).contains(&conflict_id));
    assert!(project.rem_ok(&["show", &kept]).contains("status: active"));
    assert!(
        project
            .rem_ok(&["show", &archived])
            .contains("status: active")
    );

    let batch_id = create_open_conflict_batch(&project);
    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    assert!(status.contains("unreviewed"));
    assert!(status.contains("ready: false"));
    assert!(project.rem_ok(&["conflict", "list"]).contains(&conflict_id));
    assert!(project.rem_ok(&["show", &kept]).contains("status: active"));
    assert!(
        project
            .rem_ok(&["show", &archived])
            .contains("status: active")
    );
    assert_git_clean(&project);
}

#[cfg(unix)]
#[test]
fn batch_create_commit_failure_rolls_back_ledger_and_index() {
    let project = TempProject::new("batch-create-rollback");
    project.init_rem("local");
    project.rem_ok(&["add", "# Same\nrollback acceptance"]);
    project.rem_ok(&["add", "# Same\nrollback acceptance"]);
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let index_before = fs::read(&index_path).unwrap();
    let head = project.head();
    let hook = project.vault.join(".git/hooks/pre-commit");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    let mut permissions = fs::metadata(&hook).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&hook, permissions).unwrap();

    let error = project.rem_err(&["conflict", "batch", "create", "--all-open"]);
    assert!(error.contains("git commit failed"));
    assert_eq!(project.head(), head);
    assert_eq!(fs::read(&index_path).unwrap(), index_before);
    assert!(!project.tracked_files().contains("conflicts/batches/"));
    assert!(
        project
            .rem_ok(&["conflict", "list"])
            .contains(&format!("{conflict_id}\topen\t"))
    );
    assert_git_clean(&project);
}

#[cfg(unix)]
#[test]
fn non_tty_batch_review_cannot_create_decisions() {
    let project = TempProject::new("batch-review-non-tty");
    project.init_rem("local");
    let kept = added_id(&project.rem_ok(&["add", "# Same\nresolve rollback"]));
    let other = added_id(&project.rem_ok(&["add", "# Same\nresolve rollback"]));
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    let batch_id = create_open_conflict_batch(&project);
    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let index_before = fs::read(&index_path).unwrap();
    let head = project.head();
    let error = project.rem_err(&["conflict", "batch", "review", &batch_id]);
    assert!(error.contains("requires an interactive terminal"));
    assert_eq!(project.head(), head);
    assert_eq!(fs::read(&index_path).unwrap(), index_before);
    assert!(
        project
            .rem_ok(&["conflict", "list"])
            .contains(&format!("{conflict_id}\topen\t"))
    );
    assert!(project.rem_ok(&["show", &kept]).contains("status: active"));
    assert!(project.rem_ok(&["show", &other]).contains("status: active"));
    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    assert!(status.contains("unreviewed"));
    assert!(status.contains("ready: false"));
    assert_git_clean(&project);
}

#[test]
fn conflict_accept_rejects_legacy_external_flags_before_writes() {
    let project = TempProject::new("accept-stale-external");
    project.init_rem("local");
    project.rem_ok(&["add", "# Same\nstale acceptance"]);
    let changed = added_id(&project.rem_ok(&["add", "# Same\nstale acceptance"]));
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    let changed_path = project
        .vault
        .join("memories/short")
        .join(format!("{changed}.md"));
    let raw = fs::read_to_string(&changed_path).unwrap();
    fs::write(
        &changed_path,
        raw.replace("# Same\nstale acceptance", "# Unique\nexternal edit"),
    )
    .unwrap();
    let head = project.head();

    let error = project.rem_err(&["conflict", "accept", &conflict_id, "--accept-external"]);
    assert!(error.contains("conflict accept requires an interactive terminal"));
    assert_eq!(project.head(), head);
    assert!(
        fs::read_to_string(&changed_path)
            .unwrap()
            .contains("# Unique\nexternal edit")
    );
    assert!(
        !project
            .vault
            .join("conflicts")
            .join(format!("{conflict_id}.md"))
            .exists()
    );
    assert!(project.status_short().contains(&format!("{changed}.md")));
}

#[test]
fn malformed_external_conflict_decision_blocks_commit_without_replacing_index() {
    let project = TempProject::new("invalid-conflict-decision");
    project.init_rem("local");
    project.rem_ok(&["add", "# Same\ninvalid decision"]);
    project.rem_ok(&["add", "# Same\ninvalid decision"]);
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    let decision_path = project
        .vault
        .join("conflicts")
        .join(format!("{conflict_id}.md"));
    fs::write(
        &decision_path,
        format!(
            "---\nconflict_id: {conflict_id}\ndecision: invalid\nevidence_hash: evidence-0000000000000000\naccepted_at: 1\nreason: null\n---\n"
        ),
    )
    .unwrap();
    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let index_before = fs::read(&index_path).unwrap();
    let head = project.head();

    let error = project.rem_err(&["commit", "--accept-external", "--non-interactive"]);
    assert!(error.contains("reindex produced 3 diagnostics"), "{error}");
    assert!(error.contains("human-approval trust is invalid"), "{error}");
    assert!(error.contains("conflict decision is invalid"), "{error}");
    assert_eq!(project.head(), head);
    assert_eq!(fs::read(&index_path).unwrap(), index_before);
    assert!(decision_path.is_file());
    assert!(project.status_short().contains("?? conflicts/"));

    fs::remove_file(decision_path).unwrap();
    project.rem_ok(&["rebuild"]);
    assert!(
        project
            .rem_ok(&["conflict", "list"])
            .contains(&format!("{conflict_id}\topen\t"))
    );
    assert_git_clean(&project);
}

#[test]
fn duplicate_conflict_batch_preserves_every_source_until_review() {
    let project = TempProject::new("resolve-duplicate");
    project.init_rem("local");
    let first = added_id(&project.rem_ok(&["add", "# Same\nidentical"]));
    let kept = added_id(&project.rem_ok(&["add", "# Same\nidentical"]));
    let third = added_id(&project.rem_ok(&["add", "# Same\nidentical"]));
    let listed = project.rem_ok(&["conflict", "list"]);
    let conflict_id = conflict_id_for_kind(&listed, "exact-active-duplicate");
    let head = project.head();
    let index_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();

    let invalid = project.rem_err(&["conflict", "resolve", &conflict_id, "--keep", "missing"]);
    assert!(invalid.contains("conflict resolve requires an interactive terminal"));
    assert_eq!(project.head(), head);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before
    );

    let invalid_time = project.rem_err(&[
        "conflict",
        "resolve",
        &conflict_id,
        "--keep",
        &kept,
        "--at",
        "1",
    ]);
    assert!(invalid_time.contains("conflict resolve requires an interactive terminal"));
    assert_eq!(project.head(), head);

    let rejected = project.rem_err(&["conflict", "resolve", &conflict_id, "--keep", &kept]);
    assert!(rejected.contains("conflict resolve requires an interactive terminal"));
    assert_eq!(project.head(), head);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before
    );

    let batch_id = create_open_conflict_batch(&project);
    assert!(project.rem_ok(&["conflict", "list"]).contains(&conflict_id));
    assert!(project.rem_ok(&["show", &kept]).contains("status: active"));
    assert!(project.rem_ok(&["show", &first]).contains("status: active"));
    assert!(project.rem_ok(&["show", &third]).contains("status: active"));
    assert!(
        project
            .rem_ok(&["conflict", "batch", "status", &batch_id])
            .contains("unreviewed")
    );
    assert!(
        project
            .rem_err(&["conflict", "batch", "plan", &batch_id])
            .contains("has no human decision")
    );
    assert!(
        project
            .rem_ok(&["doctor"])
            .contains("semantic conflicts pending: 1")
    );
    assert_git_clean(&project);
}

#[test]
fn semantic_conflict_batch_preserves_competing_facts_until_review() {
    let project = TempProject::new("resolve-semantic");
    project.init_rem("local");
    let vim_a = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Vim A\n@fact User | PREFERS | Vim | valid_from=2020-01-01",
    ]));
    let vim_b = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Vim B\n@fact user | prefers | vim | valid_from=2021-01-01",
    ]));
    let helix = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Helix\n@fact User | PREFERS | Helix | valid_from=2022-01-01",
    ]));
    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let keep_fact = semantic_fact_id(&index_path, &vim_a, "Vim");
    let helix_fact = semantic_fact_id(&index_path, &helix, "Helix");
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exclusive-current-conflict",
    );

    let head = project.head();
    let rejected = project.rem_err(&[
        "conflict",
        "resolve",
        &conflict_id,
        "--keep",
        &keep_fact,
        "--at",
        "2025-01-01T12:34:56Z",
    ]);
    assert!(rejected.contains("conflict resolve requires an interactive terminal"));
    assert_eq!(project.head(), head);
    let batch_id = create_open_conflict_batch(&project);
    assert!(project.rem_ok(&["conflict", "list"]).contains(&conflict_id));
    assert!(
        project
            .rem_ok(&["facts", "--entity", "User"])
            .contains(&helix)
    );

    let conn = rusqlite::Connection::open(&index_path).unwrap();
    let current_vim = conn
        .query_row(
            "SELECT COUNT(*) FROM semantic_facts
             WHERE lower(object_value) = 'vim' AND expired_at IS NULL",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    let expired_helix = conn
        .query_row(
            "SELECT expired_at FROM semantic_facts WHERE id = ?1",
            [&helix_fact],
            |row| row.get::<_, Option<String>>(0),
        )
        .unwrap();
    assert_eq!(current_vim, 2);
    assert_eq!(expired_helix, None);
    drop(conn);

    let current = project.rem_ok(&["facts", "--entity", "User"]);
    assert!(current.contains(&vim_a));
    assert!(current.contains(&vim_b));
    assert!(current.contains(&helix));
    assert!(
        project
            .rem_ok(&["conflict", "batch", "status", &batch_id])
            .contains("unreviewed")
    );
    assert_git_clean(&project);
}

#[test]
fn mixed_time_semantic_batch_leaves_source_body_unchanged_until_review() {
    let project = TempProject::new("resolve-mixed-time");
    project.init_rem("local");
    let memory_id = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Employment\n@fact User | WORKS_AT | KeepCo | valid_from=2020-01-01\n@fact User | WORKS_AT | UnixCo | valid_from=1\n@fact User | WORKS_AT | IsoCo | valid_from=2019-01-01",
    ]));
    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let keep_fact = semantic_fact_id(&index_path, &memory_id, "KeepCo");
    let learned_before = semantic_learned_at_rows(&index_path, &memory_id);
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exclusive-current-conflict",
    );

    let rejected = project.rem_err(&[
        "conflict",
        "resolve",
        &conflict_id,
        "--keep",
        &keep_fact,
        "--at",
        "2025-01-01T00:00:00Z",
    ]);
    assert!(rejected.contains("conflict resolve requires an interactive terminal"));
    let batch_id = create_open_conflict_batch(&project);
    assert!(project.rem_ok(&["conflict", "list"]).contains(&conflict_id));
    let shown = project.rem_ok(&["show", &memory_id]);
    assert!(shown.contains("@fact User | WORKS_AT | KeepCo | valid_from=2020-01-01"));
    assert!(shown.contains("@fact User | WORKS_AT | UnixCo | valid_from=1"));
    assert!(shown.contains("@fact User | WORKS_AT | IsoCo | valid_from=2019-01-01"));
    assert!(!shown.contains("expired_at="));
    assert_eq!(
        semantic_learned_at_rows(&index_path, &memory_id),
        learned_before
    );
    assert!(
        project
            .rem_ok(&["conflict", "batch", "status", &batch_id])
            .contains("unreviewed")
    );
    assert_git_clean(&project);
}

#[test]
fn non_tty_semantic_resolution_inputs_never_create_human_decisions() {
    let project = TempProject::new("resolve-non-tty");
    project.init_rem("local");
    let old = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Old\n@fact User | PREFERS | Vim | valid_from=2020-01-01",
    ]));
    let new = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# New\n@fact User | PREFERS | Helix | valid_from=2021-01-01",
    ]));
    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let keep_fact = semantic_fact_id(&index_path, &new, "Helix");
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exclusive-current-conflict",
    );
    let old_before = project.rem_ok(&["show", &old]);
    let head = project.head();
    let index_before = fs::read(&index_path).unwrap();
    for at in ["2019-01-01", "9999-01-01", "2025-01-01"] {
        let rejected = project.rem_err(&[
            "conflict",
            "resolve",
            &conflict_id,
            "--keep",
            &keep_fact,
            "--at",
            at,
        ]);
        assert!(rejected.contains("conflict resolve requires an interactive terminal"));
        assert_eq!(project.head(), head);
        assert_eq!(fs::read(&index_path).unwrap(), index_before);
        assert_eq!(project.rem_ok(&["show", &old]), old_before);
    }

    let batch_id = create_open_conflict_batch(&project);
    let unready = project.rem_err(&["conflict", "batch", "plan", &batch_id]);
    assert!(unready.contains("has no human decision"));
    assert_eq!(project.rem_ok(&["show", &old]), old_before);
    assert!(project.rem_ok(&["conflict", "list"]).contains(&conflict_id));
    assert_git_clean(&project);
}

#[test]
fn conflict_resolution_refreshes_external_edits_before_writing() {
    let project = TempProject::new("resolve-stale-external");
    project.init_rem("local");
    let kept = added_id(&project.rem_ok(&["add", "# Same\nexternal"]));
    let changed = added_id(&project.rem_ok(&["add", "# Same\nexternal"]));
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    let changed_path = project
        .vault
        .join("memories/short")
        .join(format!("{changed}.md"));
    let raw = fs::read_to_string(&changed_path).unwrap();
    fs::write(
        &changed_path,
        raw.replace("# Same\nexternal", "# Unique\nexternal edit"),
    )
    .unwrap();
    let head = project.head();

    let stale = project.rem_err(&[
        "conflict",
        "resolve",
        &conflict_id,
        "--keep",
        &kept,
        "--accept-external",
    ]);
    assert!(stale.contains("conflict resolve requires an interactive terminal"));
    assert_eq!(project.head(), head);
    assert!(
        fs::read_to_string(&changed_path)
            .unwrap()
            .contains("# Unique")
    );
    assert!(project.status_short().contains(&format!("{changed}.md")));
    assert!(project.rem_ok(&["show", &kept]).contains("status: active"));

    project.rem_ok(&["commit", "--accept-external"]);
    assert!(project.rem_ok(&["conflict", "list"]).is_empty());
    assert_git_clean(&project);
}

#[test]
fn conflict_resolution_restores_external_edits_before_selecting_members() {
    let project = TempProject::new("resolve-restore-external");
    project.init_rem("local");
    let kept = added_id(&project.rem_ok(&["add", "# Same\nrestore me"]));
    let loser = added_id(&project.rem_ok(&["add", "# Same\nrestore me"]));
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    let loser_path = project
        .vault
        .join("memories/short")
        .join(format!("{loser}.md"));
    let raw = fs::read_to_string(&loser_path).unwrap();
    fs::write(
        &loser_path,
        raw.replace("# Same\nrestore me", "# Dirty\nmanual change"),
    )
    .unwrap();

    let head = project.head();
    let blocked = project.rem_err(&[
        "conflict",
        "resolve",
        &conflict_id,
        "--keep",
        &kept,
        "--non-interactive",
    ]);
    assert!(blocked.contains("conflict resolve requires an interactive terminal"));
    assert_eq!(project.head(), head);
    assert!(
        fs::read_to_string(&loser_path)
            .unwrap()
            .contains("manual change")
    );

    let rejected_restore = project.rem_err(&[
        "conflict",
        "resolve",
        &conflict_id,
        "--keep",
        &kept,
        "--restore-external",
        "--non-interactive",
    ]);
    assert!(rejected_restore.contains("conflict resolve requires an interactive terminal"));
    assert!(
        fs::read_to_string(&loser_path)
            .unwrap()
            .contains("manual change")
    );

    let restore_approval = format!("commit:{}", project.vault.display());
    project.rem_ok(&[
        "commit",
        "--restore-external",
        "--approve-restore-external",
        &restore_approval,
    ]);
    let batch_id = create_open_conflict_batch(&project);
    assert!(project.rem_ok(&["show", &loser]).contains("status: active"));
    let queued = project.rem_ok(&["show", &loser]);
    assert!(queued.contains("# Same\nrestore me"));
    assert!(!queued.contains("manual change"));
    assert!(project.rem_ok(&["conflict", "list"]).contains(&conflict_id));
    assert!(
        project
            .rem_ok(&["conflict", "batch", "status", &batch_id])
            .contains("unreviewed")
    );
    assert_git_clean(&project);
}

#[test]
fn overlapping_conflicts_fail_batch_creation_without_source_mutation() {
    let project = TempProject::new("resolve-conflict-chain");
    project.init_rem("local");
    let body = "# Employment\n@fact User | WORKS_AT | OldCo | valid_from=2020-01-01\n@fact User | WORKS_AT | NewCo | valid_from=2021-01-01";
    let kept = added_id(&project.rem_ok(&["add", "--long", body]));
    let archived = added_id(&project.rem_ok(&["add", "--long", body]));

    let listed = project.rem_ok(&["conflict", "list"]);
    let duplicate_id = conflict_id_for_kind(&listed, "exact-active-duplicate");
    let semantic_id = conflict_id_for_kind(&listed, "exclusive-current-conflict");
    assert!(
        project
            .rem_ok(&["doctor"])
            .contains("semantic conflicts pending: 2")
    );

    let head = project.head();
    let index_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();
    let overlapping = project.rem_err(&["conflict", "batch", "create", "--all-open"]);
    assert!(
        overlapping.contains("overlap source memory"),
        "{overlapping}"
    );
    assert!(overlapping.contains(&duplicate_id));
    assert!(overlapping.contains(&semantic_id));
    assert_eq!(project.head(), head);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before
    );

    let after_duplicate = project.rem_ok(&["conflict", "list"]);
    assert!(after_duplicate.contains(&duplicate_id));
    assert!(after_duplicate.contains(&semantic_id));
    assert_eq!(after_duplicate.lines().count(), 2);
    assert!(
        project
            .rem_ok(&["doctor"])
            .contains("semantic conflicts pending: 2")
    );
    assert!(
        project
            .rem_ok(&["show", &archived])
            .contains("status: active")
    );
    assert!(project.rem_ok(&["show", &kept]).contains("status: active"));
    assert!(!project.vault.join("conflicts/batches").exists());
    assert_git_clean(&project);
}

#[test]
fn duplicate_resolution_crosses_short_and_long_storage() {
    let project = TempProject::new("resolve-cross-storage");
    project.init_rem("local");
    let short = added_id(&project.rem_ok(&["add", "--short", "# Same\ncross storage"]));
    let long = added_id(&project.rem_ok(&["add", "--long", "# Same\ncross storage"]));
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );

    let batch_id = create_open_conflict_batch(&project);

    assert!(project.rem_ok(&["show", &short]).contains("status: active"));
    assert!(project.rem_ok(&["show", &long]).contains("status: active"));
    assert!(project.rem_ok(&["conflict", "list"]).contains(&conflict_id));

    let kept = project.rem_ok(&["show", &long]);
    let queued = project.rem_ok(&["show", &short]);
    assert!(kept.contains("type: long"));
    assert!(kept.contains("status: active"));
    assert!(queued.contains("type: short"));
    assert!(queued.contains("status: active"));
    assert!(
        project
            .vault
            .join("memories/short")
            .join(format!("{short}.md"))
            .is_file()
    );
    assert!(
        project
            .vault
            .join("memories/long")
            .join(format!("{long}.md"))
            .is_file()
    );
    assert!(
        project
            .rem_ok(&["conflict", "batch", "status", &batch_id])
            .contains("unreviewed")
    );
    assert_git_clean(&project);
}

#[test]
fn conflict_list_keeps_control_characters_inside_one_tsv_cell() {
    let project = TempProject::new("conflict-tsv-cell");
    project.init_rem("local");
    project.rem_ok(&[
        "add",
        "--long",
        "# Vim\n@fact User\tName | PREFERS | Vim | valid_from=2020-01-01",
    ]);
    project.rem_ok(&[
        "add",
        "--long",
        "# Helix\n@fact User\tName | PREFERS | Helix | valid_from=2021-01-01",
    ]);

    let listed = project.rem_ok(&["conflict", "list"]);
    let columns = listed.trim_end().split('\t').collect::<Vec<_>>();
    assert_eq!(columns.len(), 7, "unexpected TSV output: {listed:?}");
    assert_eq!(columns[4], "User Name");
    assert!(!listed.contains('\r'));
    assert_git_clean(&project);
}

#[test]
fn conflict_resolution_rejects_cache_only_conflict_ids() {
    let project = TempProject::new("resolve-tampered-cache");
    project.init_rem("local");
    let kept = added_id(&project.rem_ok(&["add", "# Same\ncache evidence"]));
    let other = added_id(&project.rem_ok(&["add", "# Same\ncache evidence"]));
    let real_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    let fake_id = "conflict-cache-only";
    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    conn.execute(
        "INSERT INTO semantic_conflicts (
             id, kind, status, evidence_hash, decision, accepted_evidence_hash,
             accepted_at, reason, scope, subject_id, subject, relation, member_count
         )
         SELECT ?1, kind, status, evidence_hash, decision, accepted_evidence_hash,
                accepted_at, reason, scope, subject_id, subject, relation, member_count
         FROM semantic_conflicts WHERE id = ?2",
        [fake_id, &real_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO semantic_conflict_members (
             conflict_id, ordinal, memory_id, memory_path, memory_title, excerpt,
             memory_type, memory_kind, tags, body_hash, source, source_id,
             fact_id, object_id, object_value, valid_from, valid_to, learned_at,
             expired_at, confidence, line_number
         )
         SELECT ?1, ordinal, memory_id, memory_path, memory_title, excerpt,
                memory_type, memory_kind, tags, body_hash, source, source_id,
                fact_id, object_id, object_value, valid_from, valid_to, learned_at,
                expired_at, confidence, line_number
         FROM semantic_conflict_members WHERE conflict_id = ?2",
        [fake_id, &real_id],
    )
    .unwrap();
    drop(conn);
    assert!(project.rem_ok(&["conflict", "list"]).contains(fake_id));

    let kept_before = project.rem_ok(&["show", &kept]);
    let other_before = project.rem_ok(&["show", &other]);
    let batch_id = create_open_conflict_batch(&project);
    assert_eq!(project.rem_ok(&["show", &kept]), kept_before);
    assert_eq!(project.rem_ok(&["show", &other]), other_before);
    let listed = project.rem_ok(&["conflict", "list"]);
    assert!(listed.contains(&real_id));
    assert!(!listed.contains(fake_id));
    let batch = fs::read_to_string(
        project
            .vault
            .join("conflicts/batches")
            .join(batch_id)
            .join("batch.md"),
    )
    .unwrap();
    assert!(batch.contains(&real_id));
    assert!(!batch.contains(fake_id));
    assert_git_clean(&project);
}

#[test]
fn conflict_resolution_ignores_tampered_cached_members() {
    let project = TempProject::new("resolve-tampered-members");
    project.init_rem("local");
    let kept = added_id(&project.rem_ok(&["add", "# Same\npoisoned evidence"]));
    let loser = added_id(&project.rem_ok(&["add", "# Same\npoisoned evidence"]));
    let decoy = added_id(&project.rem_ok(&["add", "# Unique\nmust stay active"]));
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let conn = rusqlite::Connection::open(&index_path).unwrap();
    conn.execute(
        "UPDATE semantic_conflict_members
         SET memory_id = ?1, memory_path = 'memories/short/decoy.md',
             memory_title = 'poisoned decoy', excerpt = 'poisoned decoy'
         WHERE conflict_id = ?2 AND memory_id = ?3",
        [&decoy, &conflict_id, &loser],
    )
    .unwrap();
    drop(conn);
    let poisoned = project.rem_ok(&["conflict", "show", &conflict_id]);
    assert!(poisoned.contains(&decoy));
    assert!(!poisoned.contains(&loser));

    let batch_id = create_open_conflict_batch(&project);
    assert!(project.rem_ok(&["show", &loser]).contains("status: active"));
    assert!(project.rem_ok(&["show", &decoy]).contains("status: active"));
    assert!(project.rem_ok(&["show", &kept]).contains("status: active"));
    assert!(project.rem_ok(&["show", &decoy]).contains("status: active"));
    assert!(project.rem_ok(&["conflict", "list"]).contains(&conflict_id));
    let batch_item = fs::read_to_string(
        project
            .vault
            .join("conflicts/batches")
            .join(batch_id)
            .join("items")
            .join(format!("{conflict_id}.md")),
    )
    .unwrap();
    assert!(batch_item.contains(&kept));
    assert!(batch_item.contains(&loser));
    assert!(!batch_item.contains(&decoy));
    assert_git_clean(&project);
}

#[test]
fn unmerged_git_conflict_blocks_conflict_resolution_before_writes() {
    let project = TempProject::new("resolve-unmerged");
    project.init_rem("local");
    let kept = added_id(&project.rem_ok(&["add", "# Same\nunmerged guard"]));
    let loser = added_id(&project.rem_ok(&["add", "# Same\nunmerged guard"]));
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    project.create_unmerged_conflict();
    let head = project.head();

    let rejected_flag = project.rem_err(&[
        "conflict",
        "resolve",
        &conflict_id,
        "--keep",
        &kept,
        "--accept-external",
    ]);
    assert!(rejected_flag.contains("conflict resolve requires an interactive terminal"));
    let error = project.rem_err(&["conflict", "batch", "create", "--all-open"]);
    assert!(error.contains("unmerged Git conflict detected"));
    assert!(error.contains("conflict.md"));
    assert_eq!(project.head(), head);
    assert!(project.rem_ok(&["show", &kept]).contains("status: active"));
    assert!(project.rem_ok(&["show", &loser]).contains("status: active"));
    assert_eq!(
        project.git_ok(&["diff", "--name-only", "--diff-filter=U"]),
        "conflict.md\n"
    );
}

#[test]
fn transaction_lock_blocks_conflict_batch_creation_before_refresh() {
    let project = TempProject::new("resolve-transaction-lock");
    project.init_rem("local");
    let kept = added_id(&project.rem_ok(&["add", "# Same\nlock guard"]));
    let loser = added_id(&project.rem_ok(&["add", "# Same\nlock guard"]));
    let conflict_id = conflict_id_for_kind(
        &project.rem_ok(&["conflict", "list"]),
        "exact-active-duplicate",
    );
    let head = project.head();
    let lock = project.vault.join(".rem/tx/active.lock");
    fs::write(&lock, "adversarial-owner\n").unwrap();

    let error = project.rem_err(&["conflict", "batch", "create", "--all-open"]);
    assert!(error.contains("another rem transaction is active or a stale lock remains"));
    assert_eq!(project.head(), head);
    assert!(project.rem_ok(&["show", &kept]).contains("status: active"));
    assert!(project.rem_ok(&["show", &loser]).contains("status: active"));
    assert!(project.rem_ok(&["conflict", "list"]).contains(&conflict_id));

    fs::remove_file(lock).unwrap();
    assert_git_clean(&project);
}

#[test]
fn unsupported_semantic_relation_rolls_back_transaction() {
    let project = TempProject::new("semantic-relation-rollback");
    project.init_rem("local");
    let head = project.head();
    let index_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();

    let error = project.rem_err(&[
        "add",
        "--long",
        "# Invalid Relation\n@fact User | LOVES | Puma | valid_from=2025-04-02",
    ]);

    assert!(error.contains("reindex produced 1 diagnostics"));
    assert_eq!(project.head(), head);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before
    );
    assert!(!memory_files_contain(&project.vault, "Invalid Relation"));
    assert_git_clean(&project);
}

#[test]
fn semantic_rebuild_reports_unique_entities_across_memories() {
    let project = TempProject::new("semantic-unique-entities");
    project.init_rem("local");

    project.rem_ok(&[
        "add",
        "--short",
        "# Tool One\n@fact User | USES | SQLite | valid_from=2026-01-01",
    ]);
    project.rem_ok(&[
        "add",
        "--short",
        "# Tool Two\n@fact User | USES | Rust | valid_from=2026-01-02",
    ]);

    let rebuild = project.rem_ok(&["rebuild"]);
    assert!(rebuild.contains("semantic_entities=3"));
    assert!(rebuild.contains("semantic_episodes=2"));
    assert!(rebuild.contains("semantic_facts=2"));

    let uses = project.rem_ok(&["facts", "--relation", "USES"]);
    assert!(uses.contains("SQLite"));
    assert!(uses.contains("Rust"));
    assert_git_clean(&project);
}

#[test]
fn semantic_current_query_respects_future_and_bounded_validity() {
    let project = TempProject::new("semantic-current-validity");
    project.init_rem("local");

    project.rem_ok(&[
        "add",
        "--long",
        "--kind",
        "preference",
        "# Temporal Current\n@fact User | PREFERS | CurrentBounded | valid_from=2020-01-01 | valid_to=9999-01-01\n@fact User | PREFERS | FutureBrand | valid_from=9999-01-01\n@fact User | DISLIKES | ExpiredBrand | valid_from=2020-01-01 | valid_to=2021-01-01",
    ]);

    let current = project.rem_ok(&["facts", "--entity", "User"]);
    assert!(current.contains("CurrentBounded"));
    assert!(!current.contains("FutureBrand"));
    assert!(!current.contains("ExpiredBrand"));

    let all = project.rem_ok(&["facts", "--entity", "User", "--all"]);
    assert!(all.contains("CurrentBounded"));
    assert!(all.contains("FutureBrand"));
    assert!(all.contains("ExpiredBrand"));

    let historical = project.rem_ok(&["facts", "--entity", "User", "--at", "2020-06-01"]);
    assert!(historical.contains("CurrentBounded"));
    assert!(historical.contains("ExpiredBrand"));
    assert!(!historical.contains("FutureBrand"));
    assert_git_clean(&project);
}

#[test]
fn semantic_unix_time_queries_compare_numerically() {
    let project = TempProject::new("semantic-unix-time");
    project.init_rem("local");

    project.rem_ok(&[
        "add",
        "--long",
        "# Unix Time\n@fact User | USES | AncientUnixTool | valid_from=999 | valid_to=9999999999\n@fact User | USES | FutureUnixTool | valid_from=9999999999",
    ]);

    let current = project.rem_ok(&["facts", "--entity", "User"]);
    assert!(current.contains("AncientUnixTool"));
    assert!(!current.contains("FutureUnixTool"));

    let historical = project.rem_ok(&["facts", "--entity", "User", "--at", "1000"]);
    assert!(historical.contains("AncientUnixTool"));
    assert!(!historical.contains("FutureUnixTool"));
    assert_git_clean(&project);
}

#[test]
fn semantic_historical_queries_normalize_iso_and_unix_time_formats() {
    let project = TempProject::new("semantic-mixed-time-query");
    project.init_rem("local");

    project.rem_ok(&[
        "add",
        "--long",
        "# Mixed Time\n@fact User | USES | UnixTool | valid_from=1735689600 | valid_to=1735776000\n@fact User | USES | IsoTool | valid_from=2025-01-01T00:00:00Z | valid_to=2025-01-02T00:00:00Z",
    ]);

    let iso_query = project.rem_ok(&["facts", "--entity", "User", "--at", "2025-01-01T12:00:00Z"]);
    assert!(iso_query.contains("UnixTool"));
    assert!(iso_query.contains("IsoTool"));

    let unix_query = project.rem_ok(&["facts", "--entity", "User", "--at", "1735732800"]);
    assert!(unix_query.contains("UnixTool"));
    assert!(unix_query.contains("IsoTool"));
    assert_git_clean(&project);
}

#[test]
fn semantic_temporal_queries_honor_precise_and_pre_epoch_boundaries() {
    let project = TempProject::new("semantic-temporal-boundaries");
    project.init_rem("local");

    project.rem_ok(&[
        "add",
        "--long",
        "# Boundaries\n@fact User | USES | PreEpochTool | valid_from=-1 | valid_to=0\n@fact User | USES | DateTool | valid_from=2025-01-01 | valid_to=2025-01-02",
    ]);

    let pre_epoch = project.rem_ok(&["facts", "--entity", "User", "--at", "-1"]);
    assert!(pre_epoch.contains("PreEpochTool"));
    let epoch = project.rem_ok(&["facts", "--entity", "User", "--at", "0"]);
    assert!(!epoch.contains("PreEpochTool"));

    let before_end = project.rem_ok(&["facts", "--entity", "User", "--at", "2025-01-01T23:59:59Z"]);
    assert!(before_end.contains("DateTool"));
    let at_end = project.rem_ok(&["facts", "--entity", "User", "--at", "2025-01-02T00:00:00Z"]);
    assert!(!at_end.contains("DateTool"));
    assert_git_clean(&project);
}

#[test]
fn semantic_rejects_out_of_range_unix_times_and_rolls_back() {
    let project = TempProject::new("semantic-unix-overflow");
    project.init_rem("local");
    let head = project.head();

    let error = project.rem_err(&[
        "add",
        "--long",
        "# Invalid Unix\n@fact User | USES | OverflowTool | valid_from=9223372036854775808",
    ]);

    assert!(error.contains("signed 64-bit unix seconds"));
    assert_eq!(project.head(), head);
    assert!(!memory_files_contain(&project.vault, "OverflowTool"));
    assert_git_clean(&project);
}

#[test]
fn semantic_facts_reject_ambiguous_at_and_all_combination() {
    let project = TempProject::new("semantic-at-all");
    project.init_rem("local");

    let error = project.rem_err(&["facts", "--at", "2025-01-01", "--all"]);
    assert!(error.contains("cannot be used with"));
    assert_git_clean(&project);
}

#[test]
fn semantic_facts_explain_when_the_local_cache_is_missing() {
    let project = TempProject::new("semantic-missing-cache");
    project.init_rem("local");
    fs::remove_file(project.vault.join(".rem/cache/index.sqlite")).unwrap();

    let error = project.rem_err(&["facts"]);
    assert!(error.contains("semantic index does not exist"));
    assert_git_clean(&project);
}

#[test]
fn invalid_semantic_time_values_roll_back_transaction() {
    let project = TempProject::new("semantic-time-rollback");
    project.init_rem("local");
    let head = project.head();
    let index_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();

    let error = project.rem_err(&[
        "add",
        "--long",
        "# Bad Time\n@fact User | PREFERS | Puma | valid_from=2025-04-02 | valid_to=2025-01-10",
    ]);

    assert!(error.contains("reindex produced 1 diagnostics"));
    assert_eq!(project.head(), head);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before
    );
    assert!(!memory_files_contain(&project.vault, "Bad Time"));

    let error = project.rem_err(&[
        "add",
        "--long",
        "# Bad Time Format\n@fact User | PREFERS | Puma | valid_from=2025-4-2",
    ]);
    assert!(error.contains("reindex produced 1 diagnostics"));
    assert!(!memory_files_contain(&project.vault, "Bad Time Format"));

    let error = project.rem_err(&[
        "add",
        "--long",
        "# Zero Interval\n@fact User | PREFERS | Puma | valid_from=2025-04-02 | valid_to=2025-04-02T00:00:00Z",
    ]);
    assert!(error.contains("valid_to must be later"));
    assert!(!memory_files_contain(&project.vault, "Zero Interval"));
    assert_git_clean(&project);
}

#[test]
fn semantic_extraction_ignores_fact_like_text_inside_code_fences() {
    let project = TempProject::new("semantic-code-fence");
    project.init_rem("local");

    project.rem_ok(&[
        "add",
        "--short",
        "# Fact Example\n```text\n@fact User | LOVES | This should stay inert\n```\n    @fact User | LOVES | Indented code should stay inert\n@fact User | USES | SQLite | valid_from=2020-01-01",
    ]);

    let facts = project.rem_ok(&["facts", "--entity", "User", "--all"]);
    assert!(facts.contains("USES"));
    assert!(facts.contains("SQLite"));
    assert!(!facts.contains("LOVES"));
    assert!(!facts.contains("This should stay inert"));
    assert!(!facts.contains("Indented code should stay inert"));
    assert_git_clean(&project);
}

#[test]
fn semantic_facts_support_value_objects_relation_normalization_and_at_validation() {
    let project = TempProject::new("semantic-value-object");
    project.init_rem("local");

    project.rem_ok(&[
        "add",
        "--long",
        "# Value Object\n@fact User | works-at | OpenAI | valid_from=2020-01-01\n@fact User | MENTIONS | 1440 | object_kind=Value | valid_from=2020-01-01",
    ]);

    let relation = project.rem_ok(&["facts", "--relation", "works-at"]);
    assert!(relation.contains("WORKS_AT"));
    assert!(relation.contains("OpenAI"));

    let value_object = project.rem_ok(&["facts", "--entity", "1440"]);
    assert!(value_object.contains("MENTIONS"));
    assert!(value_object.contains("1440"));

    let error = project.rem_err(&["facts", "--at", "2020-1-1"]);
    assert!(error.contains("zero-padded YYYY-MM-DD"));
    assert_git_clean(&project);
}

#[test]
fn semantic_fact_output_exposes_expiration_timestamp() {
    let project = TempProject::new("semantic-expiration-output");
    project.init_rem("local");

    project.rem_ok(&[
        "add",
        "--long",
        "# Expiration\n@fact User | USES | RetiredTool | valid_from=2020-01-01 | expired_at=2021-02-03",
    ]);

    let facts = project.rem_ok(&["facts", "--entity", "User", "--all"]);
    assert!(facts.contains("RetiredTool"));
    assert!(facts.contains("2021-02-03"));
    let sourced = project.rem_ok(&["facts", "--entity", "User", "--all", "--source"]);
    assert!(sourced.contains("2021-02-03"));
    assert_git_clean(&project);
}

#[test]
fn semantic_cache_tracks_update_and_archive_lifecycle() {
    let project = TempProject::new("semantic-crud-lifecycle");
    project.init_rem("local");

    let added = project.rem_ok(&[
        "add",
        "--long",
        "# Lifecycle\n@fact User | USES | OldTool | valid_from=2020-01-01",
    ]);
    let id = added.split_whitespace().last().unwrap().to_string();
    let before_update = project.rem_ok(&["facts", "--entity", "User", "--all"]);
    assert!(before_update.contains("OldTool"));

    project.rem_ok(&[
        "update",
        &id,
        "# Lifecycle Updated\n@fact User | USES | NewTool | valid_from=2020-01-01",
    ]);
    let after_update = project.rem_ok(&["facts", "--entity", "User", "--all"]);
    assert!(after_update.contains("NewTool"));
    assert!(!after_update.contains("OldTool"));

    project.rem_ok(&["delete", &id]);
    let after_archive = project.rem_ok(&["facts", "--entity", "User", "--all"]);
    assert!(after_archive.trim().is_empty());
    assert_git_clean(&project);
}

#[test]
fn semantic_rebuild_keeps_fact_identity_and_provenance_deterministic() {
    let project = TempProject::new("semantic-deterministic-rebuild");
    project.init_rem("local");

    project.rem_ok(&[
        "add",
        "--short",
        "# Deterministic\nsource text\n@fact User | USES | SQLite | valid_from=2020-01-01",
    ]);
    let before = project.rem_ok(&["facts", "--entity", "User", "--all", "--source"]);
    project.rem_ok(&["rebuild"]);
    let after = project.rem_ok(&["facts", "--entity", "User", "--all", "--source"]);
    assert_eq!(after, before);
    assert_git_clean(&project);
}

#[test]
fn rem_commit_rebuilds_semantic_cache_from_external_markdown_edits() {
    let project = TempProject::new("semantic-external-commit");
    project.init_rem("local");

    let added = project.rem_ok(&[
        "add",
        "--short",
        "# External Edit\n@fact User | USES | OldTool | valid_from=2020-01-01",
    ]);
    let id = added.split_whitespace().last().unwrap().to_string();
    let path = project.vault.join(format!("memories/short/{id}.md"));
    let edited = fs::read_to_string(&path)
        .unwrap()
        .replace("OldTool", "ExternalTool");
    fs::write(&path, edited).unwrap();

    project.rem_ok(&["commit", "--non-interactive", "--accept-external"]);
    let facts = project.rem_ok(&["facts", "--entity", "User", "--all"]);
    assert!(facts.contains("ExternalTool"));
    assert!(!facts.contains("OldTool"));
    assert_eq!(project.last_commit_subject(), "rem: commit vault changes");
    assert_git_clean(&project);
}

#[test]
fn invalid_external_semantic_edit_preserves_markdown_and_restores_cache() {
    let project = TempProject::new("semantic-external-rollback");
    project.init_rem("local");

    let added = project.rem_ok(&[
        "add",
        "--short",
        "# External Rollback\n@fact User | USES | StableTool | valid_from=2020-01-01",
    ]);
    let id = added.split_whitespace().last().unwrap().to_string();
    let path = project.vault.join(format!("memories/short/{id}.md"));
    let head = project.head();
    let index_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();
    let invalid = fs::read_to_string(&path)
        .unwrap()
        .replace("USES | StableTool", "LOVES | BrokenTool");
    fs::write(&path, invalid).unwrap();

    let error = project.rem_err(&["commit", "--non-interactive", "--accept-external"]);
    assert!(error.contains("unsupported semantic relation"));
    assert_eq!(project.head(), head);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before
    );
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("LOVES | BrokenTool")
    );
    assert!(project.status_short().contains("memories/short/"));
}

#[cfg(unix)]
#[test]
fn rollback_preserves_unrelated_symlink_entries() {
    let project = TempProject::new("rollback-symlink");
    project.init_rem("local");

    let target = project.root.join("linked-asset.md");
    fs::write(&target, "external asset\n").unwrap();
    let link = project.vault.join("attachments/linked-asset.md");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(&target, &link).unwrap();
    project.git_commit_all("add linked asset");

    let invalid = project.vault.join("memories/long/invalid-semantic.md");
    fs::write(
        &invalid,
        "---\nid: invalid-semantic\ntype: long\nscope: user\nkind: note\nstatus: active\ncreated_at: 1\nupdated_at: 1\ntags: []\ntitle: null\nsource: fixture\nagent: null\nsession: null\nconfidence: 1.0\npromoted_from: null\nsupersedes: []\n---\n# Invalid Semantic\n@fact User | LOVES | Broken\n",
    )
    .unwrap();
    project.git_commit_all("add invalid semantic fixture");

    let error = project.rem_err(&["add", "--short", "# Fails\nrollback"]);
    assert!(error.contains("reindex produced 1 diagnostics"));
    let metadata = fs::symlink_metadata(&link).unwrap();
    assert!(metadata.file_type().is_symlink());
    assert_eq!(fs::read_link(&link).unwrap(), target);
    assert_eq!(fs::read_to_string(&link).unwrap(), "external asset\n");
    assert_git_clean(&project);
}

#[cfg(unix)]
#[test]
fn mutations_refuse_symlinked_memory_files() {
    let project = TempProject::new("symlinked-memory-mutation");
    project.init_rem("local");

    let added = project.rem_ok(&["add", "--short", "# Linked Memory\nvalid memory"]);
    let id = added.split_whitespace().last().unwrap().to_string();
    let memory_path = project.vault.join(format!("memories/short/{id}.md"));
    let target = project.root.join("linked-memory.md");
    let original = fs::read_to_string(&memory_path).unwrap();
    fs::rename(&memory_path, &target).unwrap();
    symlink(&target, &memory_path).unwrap();
    project.git_commit_all("store memory through symlink");
    let head = project.head();

    let update = project.rem_err(&["update", &id, "# Updated\nshould not write"]);
    let assert_prepared_rejection = |operation: &str, error: &str| {
        assert!(
            error.contains("resolved Prepared baseline"),
            "{operation} did not reject against the Prepared baseline: {error:?}"
        );
        assert!(
            error.contains("no memory found") || error.contains("not a regular file"),
            "{operation} did not reject the symlinked memory as unavailable/non-regular: {error:?}"
        );
        assert!(
            error.contains(&id),
            "{operation} rejection omitted the target id {id:?}: {error:?}"
        );
    };
    assert_prepared_rejection("update", &update);
    let delete = project.rem_err(&["delete", "--hard", &id, "--approve-hard-delete", &id]);
    assert_prepared_rejection("delete", &delete);
    let edit = project.rem_err(&["edit", &id]);
    assert_prepared_rejection("edit", &edit);
    let commit = project.rem_err(&["commit", "--non-interactive"]);
    assert!(commit.contains("memory file must be a regular vault file"));
    assert_eq!(project.head(), head);
    assert!(
        fs::symlink_metadata(&memory_path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), original);
    assert_git_clean(&project);
}

#[cfg(unix)]
#[test]
fn search_never_follows_symlinked_memory_files_or_directories() {
    {
        let project = TempProject::new("search-symlinked-memory");
        project.init_rem("local");
        let target = project.root.join("outside-memory.md");
        write_memory_fixture(
            &target,
            "outside-memory",
            "active",
            "# Outside Memory\noutsidesecretfile must stay outside",
        );
        let link = project.vault.join("memories/short/outside-memory.md");
        symlink(&target, &link).unwrap();

        for mode in ["--grep", "--all"] {
            let output = project.rem(&["search", mode, "outsidesecretfile"]);
            assert!(
                output.status.success(),
                "unexpected {mode} failure: {output:?}"
            );
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(!stdout.contains("outside-memory"));
            assert!(!stdout.contains("outsidesecretfile"));
            assert!(String::from_utf8_lossy(&output.stderr).contains("symlink"));
        }
    }

    {
        let project = TempProject::new("search-symlinked-directory");
        project.init_rem("local");
        let outside = project.root.join("outside-short");
        fs::create_dir(&outside).unwrap();
        write_memory_fixture(
            &outside.join("outside-directory.md"),
            "outside-directory",
            "active",
            "# Outside Directory\noutsidesecretdirectory must stay outside",
        );
        let short = project.vault.join("memories/short");
        fs::remove_dir(&short).unwrap();
        symlink(&outside, &short).unwrap();

        for mode in ["--grep", "--all"] {
            let output = project.rem(&["search", mode, "outsidesecretdirectory"]);
            assert!(
                !output.status.success(),
                "{mode} followed a symlinked directory"
            );
            assert!(!String::from_utf8_lossy(&output.stdout).contains("outside-directory"));
            assert!(String::from_utf8_lossy(&output.stderr).contains("symlinked memory directory"));
        }
    }
}

#[cfg(unix)]
#[test]
fn mutations_refuse_symlinked_vault_directories() {
    let project = TempProject::new("symlinked-vault-directory");
    project.init_rem("local");
    let short_dir = project.vault.join("memories/short");
    let outside = project.root.join("outside-short");
    fs::remove_dir(&short_dir).unwrap();
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &short_dir).unwrap();
    let head = project.head();

    let error = project.rem_err(&["add", "# Blocked\nno writes through directory links"]);
    assert!(error.contains("refusing to use symlinked vault directory"));
    assert_eq!(project.head(), head);
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

    fs::remove_file(&short_dir).unwrap();
    fs::create_dir(&short_dir).unwrap();
    assert_git_clean(&project);
}

#[cfg(unix)]
#[test]
fn mutations_refuse_symlinked_gitignore() {
    let project = TempProject::new("symlinked-gitignore");
    project.init_rem("local");

    let gitignore = project.vault.join(".gitignore");
    let target = project.root.join("linked-gitignore");
    let original = fs::read_to_string(&gitignore).unwrap();
    fs::rename(&gitignore, &target).unwrap();
    symlink(&target, &gitignore).unwrap();
    project.git_commit_all("store gitignore through symlink");
    let head = project.head();

    let error = project.rem_err(&["add", "--short", "# Blocked\nno external writes"]);
    assert!(error.contains("refusing to update symlinked .gitignore"));
    let dry_run = project.rem_err(&["commit", "--dry-run"]);
    assert!(dry_run.contains("refusing to update symlinked .gitignore"));
    assert_eq!(project.head(), head);
    assert!(
        fs::symlink_metadata(&gitignore)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), original);
    assert_git_clean(&project);
}

#[test]
fn add_source_identity_is_idempotent_and_requires_explicit_update() {
    let project = TempProject::new("source-identity");
    project.init_rem("local");

    let first = project.rem_ok(&[
        "add",
        "--short",
        "--source",
        "codex",
        "--source-id",
        "conversation-42",
        "# Original\nsame event",
    ]);
    let id = first.split_whitespace().last().unwrap().to_string();
    let first_head = project.head();

    let no_op = project.rem_ok(&[
        "add",
        "--short",
        "--source",
        "codex",
        "--source-id",
        "conversation-42",
        "# Original\nsame event\n",
    ]);
    assert!(no_op.contains(&format!("no-op {id} reason=source-identity")));
    assert_eq!(project.head(), first_head);
    assert_git_clean(&project);

    let conflicting = project.rem_err(&[
        "add",
        "--short",
        "--source",
        "codex",
        "--source-id",
        "conversation-42",
        "# Changed\nsame event was edited",
    ]);
    assert!(conflicting.contains(&format!("rem update {id}")));
    assert_eq!(project.head(), first_head);
    assert_git_clean(&project);

    let updated = project.rem_ok(&["update", &id, "# Changed\nsame event was edited"]);
    assert!(updated.contains(&format!("updated {id}")));
    let updated_head = project.head();
    assert_ne!(updated_head, first_head);
    assert_eq!(
        project.last_commit_subject(),
        format!("rem: update memory {id}")
    );

    let shown = project.rem_ok(&["show", &id]);
    assert!(shown.contains("source_id: conversation-42"));
    assert!(shown.contains("# Changed\nsame event was edited"));

    let unchanged = project.rem_ok(&["update", &id, "# Changed\nsame event was edited\n"]);
    assert!(unchanged.contains(&format!("no-op {id} reason=unchanged-body")));
    assert_eq!(project.head(), updated_head);
    assert_git_clean(&project);
}

#[test]
fn review_is_read_only_and_returns_an_explicit_action_choice() {
    let project = TempProject::new("review");
    project.init_rem("local");

    let added = project.rem_ok(&["add", "--short", "# Original\nkeep this body"]);
    let id = added.split_whitespace().last().unwrap().to_string();
    let head = project.head();

    let review = project.rem_ok_with_stdin(
        &[
            "review",
            "--id",
            &id,
            "# Replacement\nchoose but do not write",
        ],
        "update\n",
    );
    assert!(review.contains(&format!("candidate id={id}")));
    assert!(review.contains(&format!(
        "review action=update target={id} reason=explicit-target"
    )));
    assert_eq!(project.head(), head);
    assert_git_clean(&project);
    let shown = project.rem_ok(&["show", &id]);
    assert!(shown.contains("# Original\nkeep this body"));

    let no_op = project.rem_ok(&["review", "--id", &id, "# Original\nkeep this body"]);
    assert!(no_op.contains(&format!(
        "review action=no-op target={id} reason=unchanged-body"
    )));
    assert_eq!(project.head(), head);

    let add = project.rem_ok(&[
        "review",
        "--non-interactive",
        "# Unrelated\nproposed memory",
    ]);
    assert!(add.contains("review action=add target=- reason=no-explicit-target"));
    assert_eq!(project.head(), head);
    assert_git_clean(&project);
}

#[test]
fn semantic_review_recommends_explicit_actions_without_writing() {
    let project = TempProject::new("semantic-review");
    project.init_rem("local");

    let preferred = project.rem_ok(&[
        "add",
        "--long",
        "--kind",
        "preference",
        "# Preferred editor\n@fact User | PREFERS | Vim | valid_from=2020-01-01",
    ]);
    let preferred_id = preferred.split_whitespace().last().unwrap().to_string();
    let initial_head = project.head();

    let exact_body = project.rem_ok(&[
        "review",
        "--non-interactive",
        "# Preferred editor\n@fact User | PREFERS | Vim | valid_from=2020-01-01",
    ]);
    assert!(exact_body.contains(&format!(
        "review action=no-op target={preferred_id} reason=matching-body"
    )));
    assert_eq!(project.head(), initial_head);

    let exclusive = project.rem_ok(&[
        "review",
        "--non-interactive",
        "# Changed editor\n@fact user | prefers | Helix | valid_from=2020-01-01",
    ]);
    assert!(exclusive.contains(&format!("candidate id={preferred_id}")));
    assert!(exclusive.contains(&format!(
        "candidate semantic id={preferred_id} suggested=supersede reason=semantic-exclusive-conflict"
    )));
    assert!(exclusive.contains(&format!(
        "review action=supersede target={preferred_id} reason=semantic-exclusive-conflict"
    )));
    assert_eq!(project.head(), initial_head);
    assert_git_clean(&project);

    let same_fact = project.rem_ok_with_stdin(
        &[
            "review",
            "# More editor context\n@fact User | PREFERS | vim | valid_from=2020-01-01",
        ],
        "append\n",
    );
    assert!(same_fact.contains(&format!(
        "review action=append target={preferred_id} reason=semantic-same-fact"
    )));
    assert_eq!(project.head(), initial_head);
    assert_git_clean(&project);

    let tool = project.rem_ok(&[
        "add",
        "--long",
        "# Existing tool\n@fact User | USES | Git | valid_from=2020-01-01",
    ]);
    let tool_id = tool.split_whitespace().last().unwrap().to_string();
    let compatible_head = project.head();
    let compatible = project.rem_ok(&[
        "review",
        "--non-interactive",
        "# Another tool\n@fact User | USES | SQLite | valid_from=2020-01-01",
    ]);
    assert!(compatible.contains(&format!(
        "candidate semantic id={tool_id} suggested=add reason=semantic-compatible-fact"
    )));
    assert!(compatible.contains(&format!(
        "review action=add target={tool_id} reason=semantic-compatible-fact"
    )));
    assert_eq!(project.head(), compatible_head);
    assert_git_clean(&project);

    project.rem_ok(&[
        "add",
        "--long",
        "# Other preference\n@fact User | PREFERS | Emacs | valid_from=2020-01-01",
    ]);
    let ambiguous_head = project.head();
    let ambiguous = project.rem_ok(&[
        "review",
        "--non-interactive",
        "# New preference\n@fact User | PREFERS | Neovim | valid_from=2020-01-01",
    ]);
    assert!(ambiguous.contains("candidate none"));
    assert!(ambiguous.contains("candidate semantic"));
    assert!(ambiguous.contains("review action=add target=- reason=ambiguous-semantic-candidates"));
    assert_eq!(project.head(), ambiguous_head);
    assert_git_clean(&project);

    project.rem_ok(&[
        "add",
        "--long",
        "--scope",
        "project",
        "# Former employer\n@fact User | WORKS_AT | OldCo | valid_from=2000-01-01 | valid_to=2001-01-01",
    ]);
    let temporal_head = project.head();
    let expired = project.rem_ok(&[
        "review",
        "--scope",
        "project",
        "--non-interactive",
        "# Current employer\n@fact User | WORKS_AT | NewCo | valid_from=2020-01-01",
    ]);
    assert!(expired.contains("candidate none"));
    assert!(expired.contains("review action=add target=- reason=no-explicit-target"));
    assert_eq!(project.head(), temporal_head);
    assert_git_clean(&project);
}

#[test]
fn semantic_review_uses_only_the_active_side_of_a_supersede_chain() {
    let project = TempProject::new("semantic-review-supersede-chain");
    project.init_rem("local");

    let old = project.rem_ok(&[
        "add",
        "--long",
        "--kind",
        "preference",
        "# Old editor\n@fact User | PREFERS | Vim | valid_from=2020-01-01",
    ]);
    let old_id = old.split_whitespace().last().unwrap().to_string();
    let replacement_body = "# Current editor\n@fact User | PREFERS | Helix | valid_from=2020-01-01";
    let superseded = project.rem_ok(&["supersede", &old_id, replacement_body]);
    let replacement_id = superseded
        .trim()
        .strip_prefix(&format!("superseded {old_id} with "))
        .unwrap()
        .to_string();
    let head = project.head();

    let proposal = project.rem_ok(&[
        "review",
        "--non-interactive",
        "# Return to Vim\n@fact User | PREFERS | Vim | valid_from=2020-01-01",
    ]);
    assert!(proposal.contains(&format!("candidate id={replacement_id}")));
    assert!(!proposal.contains(&format!("candidate id={old_id}")));
    assert!(proposal.contains(&format!(
        "review action=supersede target={replacement_id} reason=semantic-exclusive-conflict"
    )));

    let facts = project.rem_ok(&["facts", "--relation", "PREFERS"]);
    assert!(facts.contains(&replacement_id));
    assert!(!facts.contains(&old_id));
    assert_eq!(project.head(), head);
    assert_git_clean(&project);
}

#[test]
fn append_and_supersede_are_explicit_and_preserve_provenance() {
    let project = TempProject::new("append-supersede");
    project.init_rem("local");

    let added = project.rem_ok(&[
        "add",
        "--long",
        "--kind",
        "preference",
        "--source",
        "codex",
        "--source-id",
        "event-1",
        "--agent",
        "codex",
        "--session",
        "run-1",
        "# Preferred editor\nUse Vim for terminal work.",
    ]);
    let old_id = added.split_whitespace().last().unwrap().to_string();

    let appended = project.rem_ok(&[
        "append",
        &old_id,
        "Keep the configuration portable across machines.",
    ]);
    assert!(appended.contains(&format!("appended {old_id}")));
    assert_eq!(
        project.last_commit_subject(),
        format!("rem: append memory {old_id}")
    );
    let after_append = project.head();
    let appended_memory = project.rem_ok(&["show", &old_id]);
    assert!(appended_memory.contains("Use Vim for terminal work.\n\nKeep the configuration"));

    let same_source = project.rem_err(&[
        "supersede",
        &old_id,
        "--source",
        "codex",
        "--source-id",
        "event-1",
        "# Preferred editor\nUse Helix for terminal work.",
    ]);
    assert!(same_source.contains("source identity"));
    assert_eq!(project.head(), after_append);
    assert_git_clean(&project);

    let replacement_body = "# Preferred editor\nUse Helix for terminal work.";
    let superseded = project.rem_ok(&[
        "supersede",
        &old_id,
        "--source",
        "codex",
        "--source-id",
        "event-2",
        replacement_body,
    ]);
    let replacement_id = superseded
        .trim()
        .strip_prefix(&format!("superseded {old_id} with "))
        .unwrap()
        .to_string();
    assert_ne!(replacement_id, old_id);
    assert_eq!(
        project.last_commit_subject(),
        format!("rem: supersede memory {old_id} with {replacement_id}")
    );

    let old = project.rem_ok(&["show", &old_id]);
    assert!(old.contains("status: superseded"));
    assert!(old.contains("source_id: event-1"));
    let replacement = project.rem_ok(&["show", &replacement_id]);
    assert!(replacement.contains("status: active"));
    assert!(replacement.contains("source_id: event-2"));
    assert!(replacement.contains("agent: codex"));
    assert!(replacement.contains("session: run-1"));
    assert!(replacement.contains(&format!("supersedes: [{old_id}]")));

    let listed = project.rem_ok(&["list", "--long"]);
    assert!(listed.contains(&replacement_id));
    assert!(!listed.contains(&old_id));

    let update = project.rem_err(&["update", &old_id, "# Mutated\nnot allowed"]);
    assert!(update.contains("only active memories can be updated"));
    let append = project.rem_err(&["append", &old_id, "not allowed"]);
    assert!(append.contains("only active memories can be appended"));
    project.rem_ok(&["config", "set", "editor", "false"]);
    let edit = project.rem_err(&["edit", &old_id]);
    assert!(edit.contains("only active memories can be edited"));
    let promote = project.rem_err(&["promote", &old_id]);
    assert!(promote.contains("only active memories can be promoted"));
    let delete = project.rem_err(&[
        "delete",
        "--hard",
        &old_id,
        "--approve-hard-delete",
        &old_id,
    ]);
    assert!(delete.contains("superseded memory"));

    let replacement_head = project.head();
    let no_op = project.rem_ok(&["supersede", &replacement_id, replacement_body]);
    assert!(no_op.contains(&format!("no-op {replacement_id} reason=unchanged-body")));
    assert_eq!(project.head(), replacement_head);
    assert_git_clean(&project);
}

#[test]
fn supersede_rolls_back_if_reindex_rejects_the_replacement() {
    let project = TempProject::new("supersede-rollback");
    project.init_rem("local");

    let added = project.rem_ok(&[
        "add",
        "--long",
        "# Stable preference\n@fact User | PREFERS | Vim | valid_from=2025-01-01",
    ]);
    let id = added.split_whitespace().last().unwrap().to_string();
    let head = project.head();
    let index_before = fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap();

    let error = project.rem_err(&[
        "supersede",
        &id,
        "# Invalid replacement\n@fact User | LOVES | Broken",
    ]);
    assert!(error.contains("unsupported semantic relation"));
    assert_eq!(project.head(), head);
    assert_eq!(memory_file_count(&project.vault), 1);
    assert_eq!(
        fs::read(project.vault.join(".rem/cache/index.sqlite")).unwrap(),
        index_before
    );
    let original = project.rem_ok(&["show", &id]);
    assert!(original.contains("status: active"));
    assert!(original.contains("PREFERS | Vim"));
    assert_git_clean(&project);
}

#[test]
fn no_op_mutations_still_require_a_valid_git_vault() {
    let project = TempProject::new("no-op-git-validation");
    project.init_rem("local");

    let added = project.rem_ok(&[
        "add",
        "--source",
        "codex",
        "--source-id",
        "event-1",
        "# Stable\nunchanged body",
    ]);
    let id = added.split_whitespace().last().unwrap().to_string();
    fs::rename(
        project.vault.join(".git"),
        project.vault.join(".git-disabled"),
    )
    .unwrap();

    let add = project.rem_err(&[
        "add",
        "--source",
        "codex",
        "--source-id",
        "event-1",
        "# Stable\nunchanged body",
    ]);
    assert!(add.contains("not a Git repository"));
    let update = project.rem_err(&["update", &id, "# Stable\nunchanged body"]);
    assert!(update.contains("not a Git repository"));
    let supersede = project.rem_err(&["supersede", &id, "# Stable\nunchanged body"]);
    assert!(supersede.contains("not a Git repository"));
}

#[test]
fn metadata_scalars_reject_multiline_frontmatter_injection() {
    let project = TempProject::new("metadata-scalar-validation");
    project.init_rem("local");
    let head = project.head();

    let source_id = project.rem_err(&[
        "add",
        "--source-id",
        "event-1\nstatus: archived",
        "# Blocked\nno frontmatter injection",
    ]);
    assert!(source_id.contains("source_id must be a single line"));
    let tag = project.rem_err(&[
        "add",
        "--tag",
        "safe\nstatus: archived",
        "# Blocked\nno frontmatter injection",
    ]);
    assert!(tag.contains("memory tags must be single-line values"));
    assert_eq!(project.head(), head);
    assert_eq!(memory_file_count(&project.vault), 0);
    assert_git_clean(&project);
}

#[test]
fn source_identity_scalars_round_trip_without_aliasing_special_values() {
    let project = TempProject::new("source-identity-round-trip");
    project.init_rem("local");

    for (index, source_id) in ["null", "[event,1]", "\"quoted\"", " event "]
        .into_iter()
        .enumerate()
    {
        let body = format!("# Event {index}\nopaque source identity");
        let added = project.rem_ok(&["add", "--source", "codex", "--source-id", source_id, &body]);
        let id = added.split_whitespace().last().unwrap().to_string();
        let shown = project.rem_ok(&["show", &id]);
        let rendered_source_id = match source_id {
            "null" => "source_id: \"null\"",
            "[event,1]" => "source_id: \"[event,1]\"",
            "\"quoted\"" => "source_id: \"\\\"quoted\\\"\"",
            " event " => "source_id: \" event \"",
            _ => unreachable!(),
        };
        assert!(shown.contains(rendered_source_id));

        let no_op = project.rem_ok(&["add", "--source", "codex", "--source-id", source_id, &body]);
        assert!(no_op.contains(&format!("no-op {id} reason=source-identity")));
    }

    assert_eq!(memory_file_count(&project.vault), 4);
    assert_git_clean(&project);
}

#[test]
fn external_duplicate_source_identity_blocks_commit_and_preserves_state() {
    let project = TempProject::new("duplicate-source-identity");
    project.init_rem("local");
    project.rem_ok(&[
        "add",
        "--source",
        "codex",
        "--source-id",
        "event-a",
        "# First\nsource event",
    ]);
    project.rem_ok(&[
        "add",
        "--source",
        "codex",
        "--source-id",
        "event-b",
        "# Second\nsource event",
    ]);
    let head = project.head();
    let index_path = project.vault.join(".rem/cache/index.sqlite");
    let index_before = fs::read(&index_path).unwrap();
    let second = memory_files(&project.vault)
        .into_iter()
        .find(|path| {
            fs::read_to_string(path)
                .unwrap()
                .contains("source_id: event-b")
        })
        .unwrap();
    let raw = fs::read_to_string(&second)
        .unwrap()
        .replace("source_id: event-b", "source_id: event-a");
    fs::write(&second, raw).unwrap();

    let error = project.rem_err(&["commit", "--non-interactive", "--accept-external"]);
    assert!(error.contains("duplicate source identity"));
    assert_eq!(project.head(), head);
    assert_eq!(fs::read(&index_path).unwrap(), index_before);
    assert!(
        fs::read_to_string(&second)
            .unwrap()
            .contains("source_id: event-a")
    );
    assert!(project.status_short().contains(" M memories/"));
}

#[test]
fn supersede_same_body_honors_explicit_metadata_overrides() {
    let project = TempProject::new("supersede-metadata-override");
    project.init_rem("local");
    let body = "# Stable body\nmetadata changed explicitly";
    let added = project.rem_ok(&["add", "--kind", "note", body]);
    let old_id = added.split_whitespace().last().unwrap().to_string();

    let output = project.rem_ok(&["supersede", "--kind", "decision", &old_id, body]);
    let replacement_id = output
        .trim()
        .strip_prefix(&format!("superseded {old_id} with "))
        .unwrap()
        .to_string();
    assert_ne!(replacement_id, old_id);
    assert!(
        project
            .rem_ok(&["show", &old_id])
            .contains("status: superseded")
    );
    let replacement = project.rem_ok(&["show", &replacement_id]);
    assert!(replacement.contains("kind: decision"));
    assert!(replacement.contains(body));
    assert_eq!(memory_file_count(&project.vault), 2);
    assert_git_clean(&project);
}

#[test]
fn stale_transaction_lock_blocks_mutation_and_is_reported_by_doctor() {
    let project = TempProject::new("stale-transaction-lock");
    project.init_rem("local");
    let lock = project.vault.join(".rem/tx/active.lock");
    fs::write(&lock, "stale-owner\n").unwrap();
    let head = project.head();

    let error = project.rem_err(&["add", "# Blocked\ntransaction is locked"]);
    assert!(error.contains("another rem transaction is active or a stale lock remains"));
    let dry_run = project.rem_err(&["commit", "--dry-run"]);
    assert!(dry_run.contains("another rem transaction is active or a stale lock remains"));
    let rebuild = project.rem_err(&["rebuild"]);
    assert!(rebuild.contains("another rem transaction is active or a stale lock remains"));
    assert_eq!(project.head(), head);
    assert_eq!(memory_file_count(&project.vault), 0);
    let doctor = project.rem_ok(&["doctor"]);
    assert!(doctor.contains("transaction lock present"));
    assert!(doctor.contains("active.lock"));

    fs::remove_file(lock).unwrap();
    project.rem_ok(&["add", "# Recovered\nlock was inspected and removed"]);
    assert_eq!(memory_file_count(&project.vault), 1);
    assert_git_clean(&project);
}

#[test]
fn concurrent_mutations_never_clobber_a_successful_transaction() {
    let project = TempProject::new("concurrent-mutations");
    project.init_rem("local");
    let barrier = Arc::new(Barrier::new(3));

    let spawn_add = |body: &'static str| {
        let barrier = Arc::clone(&barrier);
        let rem_home = project.rem_home.clone();
        let cwd = project.root.clone();
        thread::spawn(move || {
            barrier.wait();
            Command::new(env!("CARGO_BIN_EXE_rem"))
                .env("REM_HOME", rem_home)
                .current_dir(cwd)
                .args([
                    "add",
                    "--source",
                    "codex",
                    "--source-id",
                    "concurrent-event",
                    body,
                ])
                .output()
                .unwrap()
        })
    };

    let first = spawn_add("# Concurrent A\nfirst process");
    let second = spawn_add("# Concurrent B\nsecond process");
    barrier.wait();
    let first = first.join().unwrap();
    let second = second.join().unwrap();
    assert!(
        first.status.success() || second.status.success(),
        "both concurrent commands failed\nfirst: {}\nsecond: {}",
        String::from_utf8_lossy(&first.stderr),
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(memory_file_count(&project.vault), 1);
    assert_eq!(project.git_ok(&["rev-list", "--count", "HEAD"]).trim(), "2");
    assert_git_clean(&project);
    assert_eq!(
        fs::read_dir(project.vault.join(".rem/tx")).unwrap().count(),
        0
    );
}

#[derive(Clone, Debug)]
struct SearchRow {
    id: String,
    memory_type: String,
    source: String,
    title: String,
    score: f64,
    path: String,
}

fn search_rows(output: &str) -> Vec<SearchRow> {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let columns = line.split('\t').collect::<Vec<_>>();
            assert_eq!(
                columns.len(),
                6,
                "search row must contain six TSV columns: {line:?}"
            );
            SearchRow {
                id: columns[0].to_string(),
                memory_type: columns[1].to_string(),
                source: columns[2].to_string(),
                title: columns[3].to_string(),
                score: columns[4]
                    .parse()
                    .unwrap_or_else(|err| panic!("invalid search score {:?}: {err}", columns[4])),
                path: columns[5].to_string(),
            }
        })
        .collect()
}

fn search_row_by_id<'a>(rows: &'a [SearchRow], id: &str) -> &'a SearchRow {
    rows.iter()
        .find(|row| row.id == id)
        .unwrap_or_else(|| panic!("missing search result {id:?} in {rows:?}"))
}

fn assert_search_rows_valid(rows: &[SearchRow]) {
    let mut ids = BTreeSet::new();
    for row in rows {
        assert!(!row.id.is_empty());
        assert!(matches!(row.memory_type.as_str(), "short" | "long"));
        assert!(!row.source.is_empty());
        assert!(!row.title.is_empty());
        assert!(row.score.is_finite() && row.score >= 0.0);
        assert!(row.path.ends_with(".md"));
        assert!(
            ids.insert(row.id.as_str()),
            "duplicate search ID: {}",
            row.id
        );
    }
    for pair in rows.windows(2) {
        assert!(
            pair[0].score >= pair[1].score,
            "search scores are not descending: {rows:?}"
        );
    }
}

fn assert_doctor_requires_bm25_rebuild(output: &str) {
    assert!(
        !output.contains("BM25 cache ready"),
        "doctor misreported a corrupted BM25 cache as ready: {output}"
    );
    assert!(output.contains("BM25 cache"));
    assert!(output.contains("rem rebuild"));
}

fn write_memory_fixture(path: &Path, id: &str, status: &str, body: &str) {
    fs::write(
        path,
        format!(
            "---\nid: {id}\ntype: short\nscope: project\nkind: note\nstatus: {status}\ncreated_at: 1\nupdated_at: 1\ntags: [fixture]\ntitle: null\nsource: fixture\nsource_id: {id}\nagent: null\nsession: null\nconfidence: 1.0\npromoted_from: null\nsupersedes: []\n---\n{body}\n"
        ),
    )
    .unwrap();
}

fn assert_git_clean(project: &TempProject) {
    assert_eq!(project.status_short(), "");
}

#[cfg(unix)]
fn assert_single_recovery_conflict(project: &TempProject, relative: &str, external: &[u8]) {
    let mut journals = fs::read_dir(project.vault.join(".rem/tx"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    journals.sort();
    assert_eq!(
        journals.len(),
        1,
        "expected one retained journal: {journals:?}"
    );
    assert!(journals[0].join("journal.toml").is_file());
    assert!(!project.vault.join(".rem/tx/active.lock").exists());

    let transaction_id = journals[0].file_name().unwrap();
    let conflict_root = project
        .vault
        .join(".rem/recovery-conflicts")
        .join(transaction_id);
    let mut artifacts = fs::read_dir(&conflict_root)
        .unwrap_or_else(|err| {
            panic!(
                "missing recovery conflicts at {}: {err}",
                conflict_root.display()
            )
        })
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    artifacts.sort();
    assert_eq!(artifacts.len(), 1, "unexpected artifacts: {artifacts:?}");
    let manifest = fs::read_to_string(artifacts[0].join("manifest.toml")).unwrap();
    assert!(
        manifest
            .lines()
            .any(|line| line == format!("path = {relative:?}")),
        "recovery manifest omitted {relative:?}: {manifest}"
    );
    assert_eq!(fs::read(artifacts[0].join("external")).unwrap(), external);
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
        .unwrap_or_else(|| panic!("missing conflict kind {kind:?} in output {output:?}"))
}

fn create_open_conflict_batch(project: &TempProject) -> String {
    let output = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
    output
        .split_whitespace()
        .find(|field| field.starts_with("batch-"))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| panic!("missing batch id in output {output:?}"))
}

fn semantic_fact_id(index_path: &Path, memory_id: &str, object_value: &str) -> String {
    let conn = rusqlite::Connection::open(index_path).unwrap();
    conn.query_row(
        "SELECT id FROM semantic_facts WHERE source_memory_id = ?1 AND object_value = ?2",
        [memory_id, object_value],
        |row| row.get::<_, String>(0),
    )
    .unwrap()
}

fn semantic_learned_at_rows(index_path: &Path, memory_id: &str) -> Vec<(String, String)> {
    let conn = rusqlite::Connection::open(index_path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT object_value, learned_at FROM semantic_facts
             WHERE source_memory_id = ?1 ORDER BY object_value",
        )
        .unwrap();
    statement
        .query_map([memory_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

fn memory_file_count(vault: &Path) -> usize {
    memory_files(vault).len()
}

fn memory_files_contain(vault: &Path, needle: &str) -> bool {
    memory_files(vault).iter().any(|path| {
        fs::read_to_string(path)
            .unwrap_or_default()
            .contains(needle)
    })
}

fn memory_files(vault: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in [vault.join("memories/short"), vault.join("memories/long")] {
        if !dir.exists() {
            continue;
        }
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "md") {
                files.push(path);
            }
        }
    }
    files
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}
