use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use tempfile::TempDir;

const DEVICE_A: &str = "00112233-4455-6677-8899-aabbccddeeff";
const DEVICE_B: &str = "10112233-4455-6677-8899-aabbccddeeff";

struct Project {
    root: TempDir,
    home: PathBuf,
    vault: PathBuf,
}

impl Project {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let vault = root.path().join("vault");
        let project = Self { root, home, vault };
        project.init_vault(&project.vault, "default");
        project
    }

    fn init_vault(&self, vault: &Path, profile: &str) {
        fs::create_dir_all(vault).unwrap();
        git(vault, &["init"]);
        git(vault, &["config", "user.name", "Session Test"]);
        git(vault, &["config", "user.email", "session@example.test"]);
        git(
            vault,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/example/session-test.git",
            ],
        );
        success(self.rem(&[
            "init",
            "--root",
            vault.to_str().unwrap(),
            "--profile",
            profile,
            "--storage",
            "local",
        ]));
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rem"));
        command
            .current_dir(self.root.path())
            .env("REM_HOME", &self.home)
            .env("REM_TEST_MACHINE_ID", DEVICE_A)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("NO_COLOR", "1");
        command
    }

    fn rem(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn upsert_command(&self, client: &str, session: &str, turn: &str, at: u64) -> Command {
        let mut command = self.command();
        command.args([
            "session",
            "upsert",
            "--client",
            client,
            "--session-id",
            session,
            "--turn-id",
            turn,
            "--observed-at",
            &at.to_string(),
            "--cwd",
            self.root.path().to_str().unwrap(),
            "--progress-file",
            "-",
        ]);
        command
    }

    fn upsert(&self, client: &str, session: &str, turn: &str, at: u64, body: &str) -> String {
        success(with_stdin(
            self.upsert_command(client, session, turn, at),
            body,
        ))
    }

    fn head(&self) -> String {
        git(&self.vault, &["rev-parse", "HEAD"])
    }

    fn memories(&self) -> Vec<PathBuf> {
        fs::read_dir(self.vault.join("memories/short"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
            .collect()
    }

    fn only_memory(&self) -> PathBuf {
        let paths = self.memories();
        assert_eq!(paths.len(), 1);
        paths[0].clone()
    }

    fn commit_external(&self) {
        git(&self.vault, &["add", "."]);
        git(
            &self.vault,
            &["commit", "-m", "test: explicit external edit"],
        );
    }
}

fn with_stdin(mut command: Command, body: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn failure(output: Output) -> String {
    assert!(
        !output.status.success(),
        "unexpected success: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn git(root: &Path, args: &[&str]) -> String {
    success(
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap(),
    )
}

#[test]
fn create_update_duplicate_and_older_delivery_keep_one_memory_and_clean_git() {
    let project = Project::new();
    let created = project.upsert(
        "codex",
        "session-1",
        "turn-1",
        1000,
        "## Latest request\nShip the feature.\n\n## Progress\nImplemented parser.",
    );
    assert!(created.starts_with("session created m"));
    let path = project.only_memory();
    let original = fs::read_to_string(&path).unwrap();
    for field in [
        "scope: session",
        "type: short",
        "source: rem-session",
        "source_id: codex:session-1",
        "agent: codex",
        "session: session-1",
        "observed_at = 1000",
        "Implemented parser.",
    ] {
        assert!(original.contains(field), "missing {field}: {original}");
    }
    let head = project.head();
    assert!(
        project
            .upsert(
                "codex",
                "session-1",
                "turn-1",
                9999,
                "Repeated delivery must not replace progress."
            )
            .contains("unchanged")
    );
    assert_eq!(project.head(), head);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    assert!(
        project
            .upsert(
                "codex",
                "session-1",
                "turn-2",
                2000,
                "Parser and integration tests complete."
            )
            .contains("updated")
    );
    assert_eq!(project.only_memory(), path);
    let latest = fs::read_to_string(&path).unwrap();
    let head = project.head();
    assert!(
        project
            .upsert("codex", "session-1", "turn-1", 1000, "Old progress")
            .contains("unchanged")
    );
    assert!(
        project
            .upsert(
                "codex",
                "session-1",
                "turn-1",
                999999,
                "Replayed old completion with a later receipt timestamp."
            )
            .contains("unchanged")
    );
    assert_eq!(fs::read_to_string(path).unwrap(), latest);
    assert_eq!(project.head(), head);
    assert_eq!(git(&project.vault, &["status", "--porcelain"]), "");
    let id = project
        .only_memory()
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(success(project.rem(&["search", "--grep", "Parser and integration"])).contains(&id));
}

#[test]
fn legacy_session_state_seeds_current_event_into_durable_replay_history() {
    let project = Project::new();
    project.upsert(
        "claude-code",
        "legacy",
        "prompt:first-reply",
        1000,
        "First reply.",
    );
    let path = project.only_memory();
    let body = fs::read_to_string(&path).unwrap();
    let (prefix, progress) = body.split_once("\n```\n\n").unwrap();
    let (header, state) = prefix.split_once("```toml\n").unwrap();
    let mut state: toml::Table = toml::from_str(state).unwrap();
    state.remove("processed_turn_hashes");
    fs::write(
        &path,
        format!(
            "{header}```toml\n{}\n```\n\n{progress}",
            toml::to_string(&state).unwrap().trim_end()
        ),
    )
    .unwrap();
    project.commit_external();
    project.upsert(
        "claude-code",
        "legacy",
        "prompt:second-reply",
        2000,
        "Stop continuation completed.",
    );
    let head = project.head();
    let latest = fs::read(&path).unwrap();
    assert!(
        project
            .upsert(
                "claude-code",
                "legacy",
                "prompt:first-reply",
                9000,
                "Delayed first reply."
            )
            .contains("unchanged")
    );
    assert_eq!(project.head(), head);
    assert_eq!(fs::read(path).unwrap(), latest);
}

#[test]
fn equal_timestamps_converge_using_turn_id_order() {
    for reverse in [false, true] {
        let project = Project::new();
        let turns = if reverse {
            ["turn-z", "turn-a"]
        } else {
            ["turn-a", "turn-z"]
        };
        for turn in turns {
            project.upsert("codex", "tie", turn, 1000, turn);
        }
        let body = fs::read_to_string(project.only_memory()).unwrap();
        assert!(body.contains("turn_id = \"turn-z\""));
        assert!(body.ends_with("turn-z\n"));
    }
}

#[test]
fn clients_and_sessions_are_separate_but_a_new_device_updates_same_identity() {
    let project = Project::new();
    project.upsert("codex", "shared", "turn-1", 1000, "From device A.");
    let path = project.only_memory();
    let body_a = fs::read_to_string(&path).unwrap();
    let device_a = body_a
        .lines()
        .find(|line| line.starts_with("device = "))
        .unwrap();
    let mut command = project.upsert_command("codex", "shared", "turn-2", 2000);
    command.env("REM_TEST_MACHINE_ID", DEVICE_B);
    success(with_stdin(command, "Continued on device B."));
    let body_b = fs::read_to_string(&path).unwrap();
    let device_b = body_b
        .lines()
        .find(|line| line.starts_with("device = "))
        .unwrap();
    assert_ne!(device_a, device_b);
    let label = device_b
        .strip_prefix("device = \"")
        .unwrap()
        .trim_end_matches('"');
    assert!(
        git(&project.vault, &["log", "-1", "--format=%B"])
            .contains(&format!("Rem-Device: {label}"))
    );
    assert_eq!(project.only_memory(), path);
    project.upsert("claude-code", "shared", "turn-1", 1000, "Claude session.");
    project.upsert(
        "codex",
        "different",
        "turn-1",
        1000,
        "Another Codex session.",
    );
    assert_eq!(project.memories().len(), 3);
}

#[test]
fn explicit_profile_writes_only_that_vault_without_switching_active_profile() {
    let project = Project::new();
    let other = project.root.path().join("other");
    project.init_vault(&other, "other");
    success(project.rem(&["profile", "use", "default"]));
    let config_before = fs::read(project.home.join("config.toml")).unwrap();
    let head = project.head();
    let mut command = project.upsert_command("codex", "profiled", "turn-1", 1000);
    command.args(["--profile", "other"]);
    success(with_stdin(command, "Profile-targeted progress."));
    assert_eq!(
        fs::read(project.home.join("config.toml")).unwrap(),
        config_before
    );
    assert_eq!(project.head(), head);
    assert!(project.memories().is_empty());
    assert_eq!(
        fs::read_dir(other.join("memories/short")).unwrap().count(),
        1
    );
}

#[test]
fn expected_root_prevents_profile_redirection_and_accepts_the_pinned_vault() {
    let project = Project::new();
    let expected = project.vault.canonicalize().unwrap();
    let mut command = project.upsert_command("codex", "pinned", "turn-1", 1000);
    command.arg("--expected-root").arg(&expected);
    success(with_stdin(command, "Original vault progress."));
    let original_head = project.head();
    let original_memory = fs::read(project.only_memory()).unwrap();

    let other = project.root.path().join("other-vault");
    project.init_vault(&other, "other");
    success(project.rem(&["profile", "add", "default", other.to_str().unwrap()]));
    success(project.rem(&["profile", "use", "default"]));
    let other_head = git(&other, &["rev-parse", "HEAD"]);
    let config = fs::read(project.home.join("config.toml")).unwrap();

    let mut command = project.upsert_command("codex", "pinned", "turn-2", 2000);
    command.arg("--expected-root").arg(&expected);
    let error = failure(with_stdin(
        command,
        "This must not follow profile redirection.",
    ));
    assert!(error.contains("refusing redirected checkpoint"), "{error}");
    assert_eq!(project.head(), original_head);
    assert_eq!(git(&other, &["rev-parse", "HEAD"]), other_head);
    assert_eq!(fs::read(project.only_memory()).unwrap(), original_memory);
    assert_eq!(
        fs::read_dir(other.join("memories/short")).unwrap().count(),
        0
    );
    assert_eq!(fs::read(project.home.join("config.toml")).unwrap(), config);
}

#[test]
fn unrelated_staged_and_unstaged_changes_are_preserved_and_not_committed() {
    for staged in [false, true] {
        let project = Project::new();
        project.upsert("codex", "dirty", "turn-1", 1000, "Initial progress.");
        let path = project.only_memory();
        let body = fs::read(&path).unwrap();
        fs::write(project.vault.join("unrelated.txt"), "User-owned bytes.").unwrap();
        if staged {
            git(&project.vault, &["add", "unrelated.txt"]);
        }
        let status = git(&project.vault, &["status", "--porcelain"]);
        let staged_diff = git(&project.vault, &["diff", "--cached"]);
        let head = project.head();
        failure(with_stdin(
            project.upsert_command("codex", "dirty", "turn-2", 2000),
            "Must fail.",
        ));
        assert_eq!(project.head(), head);
        assert_eq!(fs::read(&path).unwrap(), body);
        assert_eq!(
            fs::read_to_string(project.vault.join("unrelated.txt")).unwrap(),
            "User-owned bytes."
        );
        assert_eq!(git(&project.vault, &["status", "--porcelain"]), status);
        assert_eq!(git(&project.vault, &["diff", "--cached"]), staged_diff);
    }
}

#[test]
fn archived_superseded_critical_and_incompatible_memories_are_not_resurrected() {
    for (from, to, expected) in [
        ("status: active", "status: archived", "archived"),
        ("status: active", "status: superseded", "superseded"),
        (
            "tags: [session-progress]",
            "tags: [session-progress, critical]",
            "critical",
        ),
        ("scope: session", "scope: user", "incompatible"),
        ("agent: codex", "agent: stranger", "incompatible"),
        (
            "source_id: codex:protected",
            "source_id: unexpected",
            "incompatible",
        ),
    ] {
        let project = Project::new();
        project.upsert("codex", "protected", "turn-1", 1000, "Protected snapshot.");
        let path = project.only_memory();
        let original = fs::read_to_string(&path).unwrap();
        assert!(original.contains(from), "{original}");
        fs::write(&path, original.replace(from, to)).unwrap();
        let path = if expected == "archived" {
            let archive = project
                .vault
                .join("archive")
                .join(path.file_name().unwrap());
            fs::rename(&path, &archive).unwrap();
            archive
        } else {
            path
        };
        project.commit_external();
        let head = project.head();
        let original = fs::read(&path).unwrap();
        let error = failure(with_stdin(
            project.upsert_command("codex", "protected", "turn-2", 2000),
            "Do not overwrite.",
        ));
        assert!(error.contains(expected), "{error}");
        assert_eq!(project.head(), head);
        assert_eq!(fs::read(path).unwrap(), original);
        assert_eq!(git(&project.vault, &["status", "--porcelain"]), "");
    }
}

#[test]
fn duplicate_source_identity_and_malformed_managed_state_fail_closed() {
    for duplicate in [false, true] {
        let project = Project::new();
        project.upsert("codex", "duplicate", "turn-1", 1000, "Initial.");
        let path = project.only_memory();
        let body = fs::read_to_string(&path).unwrap();
        if duplicate {
            let id = path.file_stem().unwrap().to_str().unwrap();
            fs::write(
                path.with_file_name("duplicate-memory.md"),
                body.replace(&format!("id: {id}"), "id: duplicate-memory"),
            )
            .unwrap();
        } else {
            fs::write(
                &path,
                body.replace("schema = \"rem-session-v1\"", "schema = \"unsupported\""),
            )
            .unwrap();
        }
        project.commit_external();
        let head = project.head();
        let error = failure(with_stdin(
            project.upsert_command("codex", "duplicate", "turn-2", 2000),
            "Rejected.",
        ));
        assert!(
            error.contains(if duplicate {
                "ambiguous"
            } else {
                "invalid managed state"
            }),
            "{error}"
        );
        assert_eq!(project.head(), head);
        assert_eq!(project.memories().len(), if duplicate { 2 } else { 1 });
    }
}

#[test]
fn file_input_and_invalid_input_do_not_leak_into_memory() {
    let project = Project::new();
    let progress = project.root.path().join("progress.md");
    fs::write(&progress, "File-based progress with Korean 한국어.\n").unwrap();
    success(project.rem(&[
        "session",
        "upsert",
        "--client",
        "claude-code",
        "--session-id",
        "file",
        "--turn-id",
        "turn",
        "--observed-at",
        "1000",
        "--cwd",
        project.root.path().to_str().unwrap(),
        "--progress-file",
        progress.to_str().unwrap(),
    ]));
    assert!(
        fs::read_to_string(project.only_memory())
            .unwrap()
            .contains("한국어")
    );
    let head = project.head();
    for body in [
        "".to_string(),
        " ".to_string(),
        "a\0b".to_string(),
        "x".repeat(262_145),
    ] {
        failure(with_stdin(
            project.upsert_command("codex", "invalid", "turn", 2000),
            &body,
        ));
    }
    failure(with_stdin(
        project.upsert_command("codex", "invalid\nsession", "turn", 2000),
        "Invalid ID.",
    ));
    failure(with_stdin(
        project.upsert_command("codex", "invalid", "turn", 0),
        "Invalid timestamp.",
    ));
    assert_eq!(project.head(), head);
    assert_eq!(project.memories().len(), 1);
}

#[test]
fn malformed_memory_cannot_be_mistaken_for_a_missing_session() {
    let project = Project::new();
    project.upsert("codex", "corrupt", "turn-1", 1000, "Initial progress.");
    let path = project.only_memory();
    let body = fs::read_to_string(&path)
        .unwrap()
        .replace("status: active", "status: unknown");
    fs::write(&path, &body).unwrap();
    project.commit_external();
    let head = project.head();
    let error = failure(with_stdin(
        project.upsert_command("codex", "corrupt", "turn-2", 2000),
        "Must not create a duplicate.",
    ));
    assert!(error.contains("unknown memory status"), "{error}");
    assert_eq!(project.head(), head);
    assert_eq!(project.only_memory(), path);
    assert_eq!(fs::read_to_string(path).unwrap(), body);
}

#[cfg(unix)]
#[test]
fn concurrent_external_edit_is_preserved_without_publishing_hook_progress() {
    use std::os::unix::fs::PermissionsExt;

    let project = Project::new();
    project.upsert("codex", "concurrent", "turn-1", 1000, "Initial progress.");
    let path = project.only_memory();
    let external = fs::read_to_string(&path)
        .unwrap()
        .replace("Initial progress.", "External writer owns these bytes.");
    let payload = project.root.path().join("external.md");
    fs::write(&payload, &external).unwrap();
    let actor = project.root.path().join("actor.sh");
    // Only generated tempfile paths are interpolated into this local test actor.
    fs::write(
        &actor,
        format!(
            "#!/bin/sh\ncp '{}' '{}'\n",
            payload.display(),
            path.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&actor, fs::Permissions::from_mode(0o700)).unwrap();
    let head = project.head();
    let mut command = project.upsert_command("codex", "concurrent", "turn-2", 2000);
    command
        .env(
            "REM_TEST_TRANSACTION_HOOK",
            "before-prepared-mutation-computation",
        )
        .env("REM_TEST_TRANSACTION_HOOK_COMMAND", &actor);
    failure(with_stdin(
        command,
        "Hook progress must not clobber the external writer.",
    ));
    assert_eq!(project.head(), head);
    assert_eq!(fs::read_to_string(&path).unwrap(), external);
    assert_eq!(project.memories().len(), 1);
    assert!(
        !git(&project.vault, &["log", "--all", "-p"]).contains("Hook progress must not clobber")
    );
}
