use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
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
            "rem-conflict-batch-{name}-{}-{nonce}",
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

    fn init(&self) {
        fs::create_dir_all(&self.vault).unwrap();
        self.git_ok(&["init"]);
        self.git_ok(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example/rem-conflict-batch-test.git",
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

    fn head(&self) -> String {
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_string()
    }

    fn assert_git_clean(&self) {
        assert_eq!(self.git_ok(&["status", "--short"]), "");
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn conflict_batch_queue_is_idempotent_advisory_only_and_preserves_every_source() {
    let project = TempProject::new("queue-boundaries");
    project.init();

    let duplicate_body = "# Shared runbook\nUse the same recovery procedure.";
    let duplicate_a = added_id(&project.rem_ok(&["add", "--short", duplicate_body]));
    let duplicate_b = added_id(&project.rem_ok(&["add", "--short", duplicate_body]));
    let editor_a = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Editor preference 2024\n@fact User | PREFERS | Vim | valid_from=2024-01-01",
    ]));
    let editor_b = added_id(&project.rem_ok(&[
        "add",
        "--long",
        "# Editor preference 2025\n@fact User | PREFERS | Helix | valid_from=2025-01-01",
    ]));

    let conflicts = project.rem_ok(&["conflict", "list"]);
    let conflict_ids = conflict_ids(&conflicts);
    assert_eq!(conflict_ids.len(), 2, "unexpected conflicts:\n{conflicts}");
    assert!(conflicts.contains("exact-active-duplicate"));
    assert!(conflicts.contains("exclusive-current-conflict"));

    let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
    let batch_id = created_batch_id(&created);
    assert_strong_id(&batch_id, "batch");
    assert!(
        created.contains("items=2"),
        "unexpected create output: {created}"
    );
    project.assert_git_clean();

    let batch_dir = project.vault.join("conflicts/batches").join(&batch_id);
    assert!(batch_dir.join("batch.md").is_file());
    assert_eq!(markdown_file_count(&batch_dir.join("items")), 2);
    let history_dir = project.vault.join("conflicts/history");
    assert_eq!(markdown_file_count_recursive(&history_dir), 2);

    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    assert!(status.contains(&format!("batch_id: {batch_id}")));
    assert!(status.contains("state: draft"));
    assert!(status.contains("ready: false"));
    assert!(status.contains("review_digest: -"));
    assert_eq!(status.matches("\tunreviewed\t").count(), 2, "{status}");
    for conflict_id in &conflict_ids {
        assert!(
            status.contains(conflict_id),
            "missing {conflict_id} in {status}"
        );
    }

    let head_after_create = project.head();
    let history_after_create = markdown_file_count_recursive(&history_dir);
    let repeated = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
    assert_eq!(created_batch_id(&repeated), batch_id);
    assert!(
        repeated.contains("no-op"),
        "unexpected repeat output: {repeated}"
    );
    assert_eq!(project.head(), head_after_create);
    assert_eq!(
        markdown_file_count_recursive(&history_dir),
        history_after_create
    );
    project.assert_git_clean();

    let plan_error = project.rem_err(&["conflict", "batch", "plan", &batch_id]);
    assert!(plan_error.contains("no human decision"), "{plan_error}");
    assert!(plan_error.contains("not ready"), "{plan_error}");

    let review_error = project.rem_err(&["conflict", "batch", "review", &batch_id]);
    assert!(
        review_error.contains("requires an interactive terminal"),
        "{review_error}"
    );
    assert!(
        review_error.contains("automated or piped callers cannot create human decisions"),
        "{review_error}"
    );
    assert_eq!(project.head(), head_after_create);

    let evidence = conflict_ids
        .iter()
        .map(|conflict_id| {
            let shown = project.rem_ok(&["conflict", "show", conflict_id]);
            let evidence_hash = scalar(&shown, "evidence_hash");
            assert_strong_id(&evidence_hash, "evidence");
            (conflict_id.clone(), evidence_hash)
        })
        .collect::<Vec<_>>();

    let recommendation_path = project.root.join("recommendations.toml");
    fs::write(
        &recommendation_path,
        recommendation_manifest(&batch_id, &evidence, true),
    )
    .unwrap();
    let injection_error = project.rem_err(&[
        "conflict",
        "batch",
        "recommend",
        &batch_id,
        "--file",
        recommendation_path.to_str().unwrap(),
    ]);
    assert!(
        injection_error.contains("invalid recommendation TOML"),
        "{injection_error}"
    );
    // The manifest below succeeds after removing only `human_decided_by`, proving that
    // the strict recommendation schema rejected the attempted human-decision injection.
    assert_eq!(project.head(), head_after_create);
    assert_eq!(
        markdown_file_count_recursive(&history_dir),
        history_after_create
    );

    fs::write(
        &recommendation_path,
        recommendation_manifest(&batch_id, &evidence, false),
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
    assert!(recommended.contains(&format!("recommended {batch_id}")));
    assert!(recommended.contains("items=2"));
    assert_eq!(markdown_file_count_recursive(&history_dir), 4);
    project.assert_git_clean();

    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    assert!(status.contains("ready: false"), "{status}");
    assert!(status.contains("review_digest: -"), "{status}");
    assert_eq!(status.matches("\tunreviewed\t").count(), 2, "{status}");
    let plan_error = project.rem_err(&["conflict", "batch", "plan", &batch_id]);
    assert!(plan_error.contains("no human decision"), "{plan_error}");

    for conflict_id in &conflict_ids {
        let item =
            fs::read_to_string(batch_dir.join("items").join(format!("{conflict_id}.md"))).unwrap();
        assert!(item.contains("recommended_decision: keep-both"));
        assert!(item.contains("recommended_by: fixture-llm"));
        assert!(item.contains("decision: null"));
        assert!(item.contains("human_decided_by: null"));
        assert!(item.contains("human_decided_at: null"));
    }

    let protected_sources = [duplicate_a, duplicate_b, editor_a, editor_b];
    let head_before_deletes = project.head();
    for memory_id in &protected_sources {
        let error = project.rem_err(&[
            "delete",
            memory_id,
            "--hard",
            "--approve-hard-delete",
            memory_id,
        ]);
        assert!(
            error.contains("permanently protected by the conflict decision ledger"),
            "hard-delete error for {memory_id}: {error}"
        );
        let shown = project.rem_ok(&["show", memory_id]);
        assert!(shown.contains(&format!("id: {memory_id}")));
        assert_eq!(project.head(), head_before_deletes);
    }
    project.assert_git_clean();
}

#[test]
fn advisory_risk_cannot_deescalate_intrinsic_critical_priority() {
    let project = TempProject::new("critical-risk-boundary");
    project.init();
    let body = "# Critical duplicate\nPreserve both source records.";
    project.rem_ok(&["add", "--short", "--tag", "critical", body]);
    project.rem_ok(&["add", "--short", body]);

    let listed = project.rem_ok(&["conflict", "list"]);
    let conflict_id = conflict_ids(&listed).pop().unwrap();
    let evidence_hash = scalar(
        &project.rem_ok(&["conflict", "show", &conflict_id]),
        "evidence_hash",
    );
    let batch_id =
        created_batch_id(&project.rem_ok(&["conflict", "batch", "create", "--all-open"]));
    let head_before = project.head();
    let manifest = project.root.join("critical-recommendation.toml");
    fs::write(
        &manifest,
        format!(
            "version = 1\nbatch_id = \"{batch_id}\"\nrecommended_by = \"fixture-llm\"\n\n[[recommendations]]\nconflict_id = \"{conflict_id}\"\nevidence_hash = \"{evidence_hash}\"\ndecision = \"keep-both\"\nrisk = \"uncertain\"\n"
        ),
    )
    .unwrap();
    let error = project.rem_err(&[
        "conflict",
        "batch",
        "recommend",
        &batch_id,
        "--file",
        manifest.to_str().unwrap(),
    ]);
    assert!(error.contains("cannot de-escalate critical"), "{error}");
    assert_eq!(project.head(), head_before);

    fs::write(
        &manifest,
        format!(
            "version = 1\nbatch_id = \"{batch_id}\"\nrecommended_by = \"fixture-llm\"\n\n[[recommendations]]\nconflict_id = \"{conflict_id}\"\nevidence_hash = \"{evidence_hash}\"\ndecision = \"keep-both\"\nrisk = \"critical\"\n"
        ),
    )
    .unwrap();
    project.rem_ok(&[
        "conflict",
        "batch",
        "recommend",
        &batch_id,
        "--file",
        manifest.to_str().unwrap(),
    ]);
    let item = fs::read_to_string(
        project
            .vault
            .join("conflicts/batches")
            .join(&batch_id)
            .join("items")
            .join(format!("{conflict_id}.md")),
    )
    .unwrap();
    assert!(item.contains("risk: critical"), "{item}");
    assert!(item.contains("recommended_risk: critical"), "{item}");
    let status = project.rem_ok(&["conflict", "batch", "status", &batch_id]);
    assert!(status.contains("\tcritical\t"), "{status}");
    project.assert_git_clean();
}

fn recommendation_manifest(
    batch_id: &str,
    evidence: &[(String, String)],
    inject_human_field: bool,
) -> String {
    let mut manifest =
        format!("version = 1\nbatch_id = \"{batch_id}\"\nrecommended_by = \"fixture-llm\"\n");
    for (conflict_id, evidence_hash) in evidence {
        manifest.push_str(&format!(
            "\n[[recommendations]]\nconflict_id = \"{conflict_id}\"\nevidence_hash = \"{evidence_hash}\"\ndecision = \"keep-both\"\nreason = \"advisory only; human review is still required\"\nrisk = \"normal\"\n"
        ));
        if inject_human_field {
            manifest.push_str("human_decided_by = \"forged-llm\"\n");
        }
    }
    manifest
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

fn assert_strong_id(value: &str, prefix: &str) {
    let digest = value
        .strip_prefix(&format!("{prefix}-sha256-"))
        .unwrap_or_else(|| panic!("{value:?} is not a versioned {prefix} SHA-256 id"));
    assert_eq!(digest.len(), 64, "unexpected SHA-256 length in {value}");
    assert!(
        digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "non-hex SHA-256 digest in {value}"
    );
}

fn markdown_file_count(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|value| value == "md"))
        .count()
}

fn markdown_file_count_recursive(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .map(|path| {
            if path.is_dir() {
                markdown_file_count_recursive(&path)
            } else {
                usize::from(path.extension().is_some_and(|value| value == "md"))
            }
        })
        .sum()
}
