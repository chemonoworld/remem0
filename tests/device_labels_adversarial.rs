use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Output, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::{
    ffi::OsString,
    os::unix::{ffi::OsStringExt, fs::PermissionsExt},
};

const NATIVE_ID: &str = "00112233445566778899aabbccddeeff";
const FORGED_LABEL: &str = "windows-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct AdversarialProject {
    root: PathBuf,
    rem_home: PathBuf,
    vault: PathBuf,
}

impl AdversarialProject {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rem-device-adversarial-{name}-{nonce}-{}",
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

    fn init_git(&self, object_format: Option<&str>) -> bool {
        let mut args = vec!["init", "-q"];
        let format_arg;
        if let Some(format) = object_format {
            format_arg = format!("--object-format={format}");
            args.push(&format_arg);
        }
        let init = self.git(&args);
        if !init.status.success() {
            return false;
        }
        self.git_ok(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example/rem-device-adversarial.git",
        ]);
        self.git_ok(&["config", "user.name", "rem-device-adversarial"]);
        self.git_ok(&[
            "config",
            "user.email",
            "rem-device-adversarial@example.invalid",
        ]);
        true
    }

    fn rem(&self, args: &[&str], native_id: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env("REM_TEST_MACHINE_ID", native_id)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_at_failpoint(&self, args: &[&str], native_id: &str, failpoint: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env("REM_TEST_MACHINE_ID", native_id)
            .env("REM_TEST_TRANSACTION_FAILPOINT", failpoint)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_with_git_repository_override(
        &self,
        args: &[&str],
        native_id: &str,
        git_dir: &std::path::Path,
    ) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env("REM_TEST_MACHINE_ID", native_id)
            .env("GIT_DIR", git_dir)
            .env("GIT_WORK_TREE", &self.vault)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    #[cfg(unix)]
    fn rem_with_os_identity(&self, args: &[&str], native_id: &OsString) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .env("REM_TEST_MACHINE_ID", native_id)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_ok(&self, args: &[&str], native_id: &str) -> String {
        let output = self.rem(args, native_id);
        assert!(
            output.status.success(),
            "rem {args:?} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn rem_init(&self, native_id: &str) {
        self.rem_ok(
            &[
                "init",
                "--root",
                self.vault.to_str().unwrap(),
                "--storage",
                "git",
            ],
            native_id,
        );
        self.assert_clean();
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
            "git {args:?} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn head(&self) -> String {
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_string()
    }

    fn commit_tree(&self, tree: &str, parent: &str, message: &[u8]) -> String {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(&self.vault)
            .args(["commit-tree", tree, "-p", parent])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(message).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "git commit-tree failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn manual_commit(&self, name: &str, body: &str, message: &str) -> String {
        fs::write(self.vault.join(name), body).unwrap();
        self.git_ok(&["add", "--", name]);
        self.git_ok(&["commit", "-q", "-m", message]);
        self.head()
    }

    fn index_path(&self) -> PathBuf {
        self.vault.join(".rem/cache/index.sqlite")
    }

    fn device_rows(&self) -> BTreeMap<String, String> {
        let conn = rusqlite::Connection::open(self.index_path()).unwrap();
        let mut statement = conn
            .prepare("SELECT commit_id, device_label FROM commit_devices ORDER BY commit_id")
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()
            .unwrap()
    }

    fn head_device_label(&self) -> String {
        self.git_ok(&[
            "show",
            "-s",
            "--format=%(trailers:key=Rem-Device,valueonly)",
            "HEAD",
        ])
        .trim()
        .to_string()
    }

    fn assert_clean(&self) {
        assert_eq!(self.git_ok(&["status", "--short"]), "");
    }
}

impl Drop for AdversarialProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn hostile_trailers_large_messages_and_all_refs_rebuild_deterministically() {
    let project = AdversarialProject::new("git-history");
    assert!(project.init_git(None));
    project.rem_init(NATIVE_ID);

    let base = project.head();
    let native_label = project.head_device_label();
    let tree = project
        .git_ok(&["rev-parse", &format!("{base}^{{tree}}")])
        .trim()
        .to_string();
    let mut expected = BTreeMap::from([(base.clone(), native_label)]);
    let mut parent = base.clone();

    let mut cases = vec![
        (b"legacy commit without trailer\n".to_vec(), "UNDEFINED"),
        (
            format!("valid forged metadata\n\nRem-Device: {FORGED_LABEL}\n").into_bytes(),
            FORGED_LABEL,
        ),
        (
            b"uppercase value\n\nRem-Device: windows-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n".to_vec(),
            "UNDEFINED",
        ),
        (
            format!("duplicate values\n\nRem-Device: {FORGED_LABEL}\nRem-Device: {FORGED_LABEL}\n")
                .into_bytes(),
            "UNDEFINED",
        ),
        (
            format!("empty duplicate\n\nRem-Device:\nRem-Device: {FORGED_LABEL}\n").into_bytes(),
            "UNDEFINED",
        ),
        (
            format!("non-final block\n\nRem-Device: {FORGED_LABEL}\n\nordinary final paragraph\n")
                .into_bytes(),
            "UNDEFINED",
        ),
        (
            format!("case-insensitive key\n\nrem-device: {FORGED_LABEL}\n").into_bytes(),
            FORGED_LABEL,
        ),
        (
            b"explicit fallback\n\nRem-Device: UNDEFINED\n".to_vec(),
            "UNDEFINED",
        ),
        (
            format!("folded value\n\nRem-Device: {FORGED_LABEL}\n continuation\n").into_bytes(),
            "UNDEFINED",
        ),
    ];
    let mut invalid_utf8 = b"non utf8 value\n\nRem-Device: ".to_vec();
    invalid_utf8.extend_from_slice(&[0xff, 0xfe, b'\n']);
    cases.push((invalid_utf8, "UNDEFINED"));
    let mut huge = b"large body\n\n".to_vec();
    huge.extend(std::iter::repeat_n(b'x', 1024 * 1024));
    huge.extend_from_slice(format!("\n\nRem-Device: {FORGED_LABEL}\n").as_bytes());
    cases.push((huge, FORGED_LABEL));

    for (message, expected_label) in cases {
        let commit = project.commit_tree(&tree, &parent, &message);
        expected.insert(commit.clone(), expected_label.to_string());
        parent = commit;
    }
    project.git_ok(&[
        "update-ref",
        "refs/heads/adversarial-device-history",
        &parent,
    ]);
    project.git_ok(&[
        "update-ref",
        "refs/tags/adversarial-device-history",
        &parent,
    ]);

    let unreachable = project.commit_tree(
        &tree,
        &base,
        format!("unreachable\n\nRem-Device: {FORGED_LABEL}\n").as_bytes(),
    );
    let history_before = project.git_ok(&["rev-list", "--all"]);
    let rebuild = project.rem_ok(&["rebuild"], NATIVE_ID);

    assert!(rebuild.contains("commits=12"), "{rebuild}");
    assert!(rebuild.contains("devices=2"), "{rebuild}");
    assert!(rebuild.contains("undefined_commits=8"), "{rebuild}");
    assert_eq!(project.device_rows(), expected);
    assert!(!project.device_rows().contains_key(&unreachable));
    assert_eq!(project.git_ok(&["rev-list", "--all"]), history_before);
    project.assert_clean();
}

#[test]
fn next_mutation_replaces_legacy_schema_and_indexes_direct_git_history() {
    let project = AdversarialProject::new("automatic-migration");
    assert!(project.init_git(None));
    project.rem_init(NATIVE_ID);
    let initial = project.head();
    let device_label = project.head_device_label();
    let legacy = project.manual_commit(
        "legacy-direct.md",
        "manual history\n",
        "manual commit without REM trailers",
    );
    let history_before = project.git_ok(&["rev-list", "--all"]);

    let stale_doctor = project.rem_ok(&["doctor"], NATIVE_ID);
    assert!(
        stale_doctor.contains("does not match reachable Git history"),
        "direct Git history did not make the derived cache stale: {stale_doctor}"
    );

    let conn = rusqlite::Connection::open(project.index_path()).unwrap();
    conn.execute_batch("DROP TABLE commit_devices; DROP TABLE commit_device_meta;")
        .unwrap();
    drop(conn);

    project.rem_ok(
        &[
            "add",
            "--short",
            "# Automatic migration\nrebuild old device cache during mutation",
        ],
        NATIVE_ID,
    );
    let newest = project.head();
    let rows = project.device_rows();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows.get(&initial), Some(&device_label));
    assert_eq!(rows.get(&legacy).map(String::as_str), Some("UNDEFINED"));
    assert_eq!(rows.get(&newest), Some(&device_label));
    assert_eq!(
        project
            .git_ok(&["rev-list", "--all"])
            .strip_prefix(&format!("{newest}\n")),
        Some(history_before.as_str())
    );
    let conn = rusqlite::Connection::open(project.index_path()).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT schema_version FROM commit_device_meta WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        1
    );
    drop(conn);
    let doctor = project.rem_ok(&["doctor"], NATIVE_ID);
    assert!(
        doctor.contains("commit device cache ready commits=3 devices=1 undefined=1"),
        "{doctor}"
    );
    project.assert_clean();
}

#[test]
fn sha256_git_object_ids_round_trip_through_transactions_and_rebuild() {
    let project = AdversarialProject::new("sha256");
    if !project.init_git(Some("sha256")) {
        eprintln!("skipping SHA-256 Git test because this Git build does not support it");
        return;
    }
    project.rem_init(NATIVE_ID);
    assert_eq!(project.head().len(), 64);
    project.rem_ok(
        &[
            "add",
            "--short",
            "# SHA-256 repository\nfull-width object id",
        ],
        NATIVE_ID,
    );
    let rebuild = project.rem_ok(&["rebuild"], NATIVE_ID);
    assert!(rebuild.contains("commits=2"), "{rebuild}");
    assert!(rebuild.contains("devices=1"), "{rebuild}");
    let rows = project.device_rows();
    assert_eq!(rows.len(), 2);
    assert!(rows.keys().all(|commit_id| commit_id.len() == 64));
    let device_label = project.head_device_label();
    assert!(rows.values().all(|label| label == &device_label));
    project.assert_clean();
}

#[cfg(unix)]
#[test]
fn non_utf8_and_injection_shaped_native_ids_fall_back_without_leaking() {
    let non_utf8_project = AdversarialProject::new("non-utf8-id");
    assert!(non_utf8_project.init_git(None));
    let invalid = OsString::from_vec(vec![0xff, 0xfe, 0xfd]);
    let output = non_utf8_project.rem_with_os_identity(
        &[
            "init",
            "--root",
            non_utf8_project.vault.to_str().unwrap(),
            "--storage",
            "git",
        ],
        &invalid,
    );
    assert!(
        output.status.success(),
        "non-UTF-8 identity blocked init: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(non_utf8_project.head_device_label(), "UNDEFINED");
    assert_eq!(
        non_utf8_project
            .device_rows()
            .values()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["UNDEFINED"]
    );
    non_utf8_project.assert_clean();

    let injection_project = AdversarialProject::new("injection-id");
    assert!(injection_project.init_git(None));
    let hostile =
        "00112233445566778899aabbccddeeff\nRem-Device: windows-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    injection_project.rem_init(hostile);
    let message = injection_project.git_ok(&["show", "-s", "--format=%B", "HEAD"]);
    assert_eq!(
        message
            .lines()
            .filter(|line| line.starts_with("Rem-Device:"))
            .collect::<Vec<_>>(),
        vec!["Rem-Device: UNDEFINED"]
    );
    assert!(!message.contains("windows-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
    assert_eq!(injection_project.head_device_label(), "UNDEFINED");
    assert!(
        fs::read_dir(injection_project.vault.join(".rem/tx"))
            .unwrap()
            .next()
            .is_none(),
        "successful transaction left a journal containing hostile input"
    );
    injection_project.assert_clean();
}

#[test]
fn crash_journal_and_index_never_persist_the_raw_native_identity() {
    let project = AdversarialProject::new("crash-privacy");
    assert!(project.init_git(None));
    project.rem_init(NATIVE_ID);
    let raw_other_device = "FFEEDDCC-BBAA-9988-7766-554433221100";
    let crashed = project.rem_at_failpoint(
        &[
            "add",
            "--short",
            "# Crash privacy\nraw device identity must never persist",
        ],
        raw_other_device,
        "after-index",
    );
    assert_eq!(crashed.status.code(), Some(86));

    let tx_root = project.vault.join(".rem/tx");
    let tx_dir = fs::read_dir(&tx_root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .expect("failpoint must leave a durable transaction journal");
    let journal = fs::read_to_string(tx_dir.join("journal.toml")).unwrap();
    assert!(journal.contains("device_label = \""), "{journal}");
    assert!(!journal.contains(raw_other_device));
    assert!(
        !fs::read(project.index_path())
            .unwrap()
            .windows(raw_other_device.len())
            .any(|window| window == raw_other_device.as_bytes())
    );
    assert!(
        !project
            .git_ok(&["log", "--all", "--format=%B"])
            .contains(raw_other_device)
    );
}

#[cfg(unix)]
#[test]
fn post_commit_cache_destruction_rolls_back_head_markdown_and_index() {
    let project = AdversarialProject::new("post-commit-cache-destruction");
    assert!(project.init_git(None));
    project.rem_init(NATIVE_ID);
    let head_before = project.head();
    let index_before = fs::read(project.index_path()).unwrap();

    let hook = project.vault.join(".git/hooks/post-commit");
    fs::write(&hook, "#!/bin/sh\n: > .rem/cache/index.sqlite\n").unwrap();
    let mut permissions = fs::metadata(&hook).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&hook, permissions).unwrap();

    let result = project.rem(
        &[
            "add",
            "--short",
            "# Cache sabotage\nadversarial-post-commit-cache-token",
        ],
        NATIVE_ID,
    );
    assert!(
        !result.status.success(),
        "post-commit cache destruction unexpectedly succeeded"
    );
    assert_eq!(project.head(), head_before);
    assert_eq!(fs::read(project.index_path()).unwrap(), index_before);
    assert!(
        !project
            .git_ok(&["log", "--all", "-p"])
            .contains("adversarial-post-commit-cache-token")
    );
    project.assert_clean();
    let doctor = project.rem_ok(&["doctor"], NATIVE_ID);
    assert!(
        doctor.contains("commit device cache ready commits=1 devices=1 undefined=0"),
        "{doctor}"
    );
}

#[test]
fn replacement_objects_cannot_substitute_or_inflate_authoritative_history() {
    let project = AdversarialProject::new("replacement-objects");
    assert!(project.init_git(None));
    project.rem_init(NATIVE_ID);
    let base = project.head();
    let native_label = project.head_device_label();
    let legacy = project.manual_commit(
        "legacy-replaced.md",
        "original commit has no attribution\n",
        "legacy commit without trailer",
    );
    let tree = project
        .git_ok(&["rev-parse", &format!("{legacy}^{{tree}}")])
        .trim()
        .to_string();
    let replacement = project.commit_tree(
        &tree,
        &base,
        format!("replacement view\n\nRem-Device: {FORGED_LABEL}\n").as_bytes(),
    );
    project.git_ok(&["replace", &legacy, &replacement]);

    let rebuild = project.rem_ok(&["rebuild"], NATIVE_ID);
    assert!(rebuild.contains("commits=2"), "{rebuild}");
    assert!(rebuild.contains("devices=1"), "{rebuild}");
    assert!(rebuild.contains("undefined_commits=1"), "{rebuild}");
    assert_eq!(
        project.device_rows(),
        BTreeMap::from([(base, native_label), (legacy, "UNDEFINED".to_string()),])
    );
    assert!(!project.device_rows().contains_key(&replacement));
    let doctor = project.rem_ok(&["doctor"], NATIVE_ID);
    assert!(
        doctor.contains("commit device cache ready commits=2 devices=1 undefined=1"),
        "{doctor}"
    );
    project.assert_clean();
}

#[test]
fn repository_trailer_configuration_cannot_redefine_device_attribution() {
    let project = AdversarialProject::new("trailer-config");
    assert!(project.init_git(None));
    project.rem_init(NATIVE_ID);
    let commit = project.head();
    let native_label = project.head_device_label();
    project.git_ok(&["config", "trailer.separators", "="]);
    project.git_ok(&["config", "trailer.Rem-Device.key", "X-Device"]);

    let rebuild = project.rem_ok(&["rebuild"], NATIVE_ID);
    assert!(rebuild.contains("commits=1"), "{rebuild}");
    assert!(rebuild.contains("devices=1"), "{rebuild}");
    assert!(rebuild.contains("undefined_commits=0"), "{rebuild}");
    assert_eq!(
        project.device_rows(),
        BTreeMap::from([(commit, native_label)])
    );
    let doctor = project.rem_ok(&["doctor"], NATIVE_ID);
    assert!(
        doctor.contains("commit device cache ready commits=1 devices=1 undefined=0"),
        "{doctor}"
    );
    project.assert_clean();
}

#[test]
fn inherited_git_repository_overrides_cannot_redirect_device_history() {
    let project = AdversarialProject::new("git-environment-redirect");
    assert!(project.init_git(None));
    project.rem_init(NATIVE_ID);
    let expected = project.device_rows();

    let other = project.root.join("redirected-git-dir");
    fs::create_dir_all(&other).unwrap();
    for args in [
        &["init", "-q"][..],
        &["config", "user.name", "redirected"][..],
        &["config", "user.email", "redirected@example.invalid"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/redirected.git",
        ][..],
        &["commit", "-q", "--allow-empty", "-m", "redirected history"][..],
    ] {
        let output = Command::new("git")
            .arg("-C")
            .arg(&other)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "redirected git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let output =
        project.rem_with_git_repository_override(&["rebuild"], NATIVE_ID, &other.join(".git"));
    assert!(
        output.status.success(),
        "rebuild failed under inherited Git environment: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(project.device_rows(), expected);
    let doctor = project.rem_ok(&["doctor"], NATIVE_ID);
    assert!(
        doctor.contains("commit device cache ready commits=1"),
        "{doctor}"
    );
    project.assert_clean();
}

#[cfg(unix)]
#[test]
fn post_commit_replacement_cannot_bypass_exact_commit_verification() {
    let project = AdversarialProject::new("post-commit-replacement");
    assert!(project.init_git(None));
    project.rem_init(NATIVE_ID);
    let head_before = project.head();
    let cache_before = fs::read(project.index_path()).unwrap();
    let device_rows_before = project.device_rows();

    let hook = project.vault.join(".git/hooks/post-commit");
    fs::write(
        &hook,
        r#"#!/bin/sh
set -eu
good=$(git rev-parse HEAD)
parent=$(git rev-parse HEAD^)
tree=$(git rev-parse "$good^{tree}")
bad=$(printf '%s\n' 'replacement-hidden commit without REM trailers' | git commit-tree "$tree" -p "$parent")
printf '%s\n' "$good" > "$(git rev-parse --git-path rem-good-candidate)"
printf '%s\n' "$bad" > "$(git rev-parse --git-path rem-bad-replacement)"
git update-ref HEAD "$bad" "$good"
git replace "$bad" "$good"
"#,
    )
    .unwrap();
    let mut permissions = fs::metadata(&hook).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&hook, permissions).unwrap();

    let result = project.rem(
        &[
            "add",
            "--short",
            "# Replacement bypass\npost-commit replacement must not validate",
        ],
        NATIVE_ID,
    );
    assert!(
        !result.status.success(),
        "replacement-hidden commit unexpectedly passed exact verification"
    );
    let error = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        error.contains("commit or commit topology")
            || error.contains("exact")
            || error.contains("refusing"),
        "unexpected replacement error: {error}"
    );

    let good = fs::read_to_string(project.vault.join(".git/rem-good-candidate"))
        .unwrap()
        .trim()
        .to_owned();
    let bad = fs::read_to_string(project.vault.join(".git/rem-bad-replacement"))
        .unwrap()
        .trim()
        .to_owned();
    assert_ne!(good, bad);
    assert_ne!(bad, head_before);
    assert_eq!(project.head(), bad, "rem reset an unknown replacement OID");
    assert_eq!(
        project.git_ok(&["rev-parse", &format!("{good}^")]).trim(),
        head_before
    );
    assert_eq!(
        project.git_ok(&["rev-parse", &format!("{bad}^")]).trim(),
        head_before
    );
    assert_eq!(
        project
            .git_ok(&["rev-parse", &format!("{good}^{{tree}}")])
            .trim(),
        project
            .git_ok(&["rev-parse", &format!("{bad}^{{tree}}")])
            .trim()
    );
    let raw_bad = Command::new("git")
        .arg("-C")
        .arg(&project.vault)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .args(["cat-file", "commit", &bad])
        .output()
        .unwrap();
    assert!(raw_bad.status.success());
    assert!(
        String::from_utf8_lossy(&raw_bad.stdout)
            .contains("replacement-hidden commit without REM trailers")
    );
    assert!(
        !raw_bad
            .stdout
            .windows(b"Rem-Transaction:".len())
            .any(|window| { window == b"Rem-Transaction:" })
    );

    let memory_files = fs::read_dir(project.vault.join("memories/short"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "md"))
        .collect::<Vec<_>>();
    assert_eq!(memory_files.len(), 1);
    let transaction_bytes = fs::read(&memory_files[0]).unwrap();
    assert!(
        transaction_bytes
            .windows(b"post-commit replacement must not validate".len())
            .any(|window| window == b"post-commit replacement must not validate")
    );
    assert_eq!(
        project.git_ok(&["write-tree"]).trim(),
        project
            .git_ok(&["rev-parse", &format!("{good}^{{tree}}")])
            .trim()
    );
    assert_eq!(project.git_ok(&["status", "--short"]), "");

    let tx_root = project.vault.join(".rem/tx");
    let journals = fs::read_dir(&tx_root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    assert_eq!(journals.len(), 1, "unknown replacement lost its journal");
    let journal_path = journals[0].join("journal.toml");
    let journal_before_recovery = fs::read(&journal_path).unwrap();
    let journal =
        toml::from_str::<toml::Value>(std::str::from_utf8(&journal_before_recovery).unwrap())
            .unwrap();
    assert_eq!(
        journal
            .get("candidate_commit_id")
            .and_then(toml::Value::as_str),
        Some(good.as_str())
    );
    assert_eq!(
        journal.get("commit_id").and_then(toml::Value::as_str),
        None,
        "replacement was falsely finalized"
    );
    assert_eq!(project.device_rows(), device_rows_before);
    let cache_before_recovery = fs::read(project.index_path()).unwrap();
    assert_ne!(cache_before_recovery, cache_before);
    let refs_before_recovery = project.git_ok(&["show-ref"]);
    let index_tree_before_recovery = project.git_ok(&["write-tree"]);
    let status_before_recovery = project.git_ok(&["status", "--short"]);
    assert!(!tx_root.join("active.lock").exists());

    let recovery = project.rem(&["recover"], NATIVE_ID);
    assert!(
        !recovery.status.success(),
        "unknown replacement recovery succeeded"
    );
    let recovery_error = format!(
        "{}{}",
        String::from_utf8_lossy(&recovery.stdout),
        String::from_utf8_lossy(&recovery.stderr)
    );
    assert!(
        recovery_error.contains("exact in-flight commit")
            || recovery_error.contains("HEAD")
            || recovery_error.contains("refusing"),
        "unexpected replacement recovery error: {recovery_error}"
    );
    assert_eq!(project.head(), bad);
    assert_eq!(project.git_ok(&["show-ref"]), refs_before_recovery);
    assert_eq!(project.git_ok(&["write-tree"]), index_tree_before_recovery);
    assert_eq!(
        project.git_ok(&["status", "--short"]),
        status_before_recovery
    );
    assert_eq!(fs::read(&memory_files[0]).unwrap(), transaction_bytes);
    assert_eq!(
        fs::read(project.index_path()).unwrap(),
        cache_before_recovery
    );
    assert_eq!(fs::read(&journal_path).unwrap(), journal_before_recovery);
    assert_eq!(project.device_rows(), device_rows_before);
    assert!(journal_path.is_file());
    assert!(!tx_root.join("recovery.lock").exists());

    assert!(hook.is_file());
}

#[test]
fn wal_reader_blocks_rebuild_without_publishing_a_partial_index() {
    let project = AdversarialProject::new("wal-reader-rebuild");
    assert!(project.init_git(None));
    project.rem_init(NATIVE_ID);
    let expected = project.device_rows();

    let conn = rusqlite::Connection::open(project.index_path()).unwrap();
    let journal_mode = conn
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))
        .unwrap();
    assert_eq!(journal_mode, "wal");
    conn.execute_batch("PRAGMA wal_autocheckpoint=0;").unwrap();
    conn.execute(
        "UPDATE commit_devices SET device_label = ?1",
        [FORGED_LABEL],
    )
    .unwrap();
    conn.execute_batch("BEGIN;").unwrap();
    assert_eq!(
        conn.query_row("SELECT device_label FROM commit_devices", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap(),
        FORGED_LABEL
    );

    let blocked = project.rem(&["rebuild"], NATIVE_ID);
    assert!(
        !blocked.status.success(),
        "rebuild unexpectedly replaced an index with a live WAL reader"
    );
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("SQLite sidecar"),
        "unexpected rebuild failure: {}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert!(
        project
            .device_rows()
            .values()
            .all(|label| label == FORGED_LABEL)
    );
    assert_eq!(
        conn.query_row("SELECT device_label FROM commit_devices", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap(),
        FORGED_LABEL,
        "the already-open reader should retain its transaction snapshot"
    );
    conn.execute_batch("COMMIT;").unwrap();
    drop(conn);

    let rebuild = project.rem_ok(&["rebuild"], NATIVE_ID);
    assert!(rebuild.contains("commits=1"), "{rebuild}");
    assert_eq!(project.device_rows(), expected);

    let doctor = project.rem_ok(&["doctor"], NATIVE_ID);
    assert!(
        doctor.contains("commit device cache ready commits=1 devices=1 undefined=0"),
        "{doctor}"
    );
    project.assert_clean();
}

#[test]
fn active_wal_writer_makes_rebuild_fail_without_publishing_a_partial_index() {
    let project = AdversarialProject::new("wal-writer-rebuild");
    assert!(project.init_git(None));
    project.rem_init(NATIVE_ID);
    let expected = project.device_rows();

    let conn = rusqlite::Connection::open(project.index_path()).unwrap();
    let journal_mode = conn
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))
        .unwrap();
    assert_eq!(journal_mode, "wal");
    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    conn.execute(
        "UPDATE commit_devices SET device_label = ?1",
        [FORGED_LABEL],
    )
    .unwrap();

    let blocked = project.rem(&["rebuild"], NATIVE_ID);
    assert!(
        !blocked.status.success(),
        "rebuild unexpectedly replaced an index with an active WAL writer"
    );
    conn.execute_batch("ROLLBACK;").unwrap();
    drop(conn);
    assert_eq!(project.device_rows(), expected);

    let retry = project.rem_ok(&["rebuild"], NATIVE_ID);
    assert!(retry.contains("commits=1"), "{retry}");
    assert_eq!(project.device_rows(), expected);
    assert!(
        fs::read_dir(project.vault.join(".rem/cache"))
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("index.sqlite.tmp-")),
        "failed rebuild left a temporary database"
    );
    project.assert_clean();
}
