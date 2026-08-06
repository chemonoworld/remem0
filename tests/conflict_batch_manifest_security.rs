#[cfg(not(unix))]
#[test]
fn manifest_path_security_scenarios_are_explicitly_skipped_off_unix() {
    eprintln!(
        "skipping manifest symlink/FIFO security E2E: Unix file types are unavailable on this platform"
    );
}

#[cfg(unix)]
mod unix {
    use std::{
        collections::BTreeMap,
        fs,
        os::unix::fs::symlink,
        path::{Path, PathBuf},
        process::{Command, Output},
        time::{SystemTime, UNIX_EPOCH},
    };

    #[derive(Debug, Eq, PartialEq)]
    enum NodeSnapshot {
        Directory,
        File(Vec<u8>),
        Symlink(PathBuf),
        Other,
    }

    #[derive(Debug, Eq, PartialEq)]
    struct SecuritySnapshot {
        head: String,
        git_status: Vec<u8>,
        index: Vec<u8>,
        batches: BTreeMap<PathBuf, NodeSnapshot>,
        history: BTreeMap<PathBuf, NodeSnapshot>,
        sources: BTreeMap<PathBuf, NodeSnapshot>,
    }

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
                "rem-manifest-security-{name}-{}-{nonce}",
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
                "https://github.com/example/rem-manifest-security-test.git",
            ]);
            self.rem_ok(&[
                "init",
                "--root",
                self.vault.to_str().unwrap(),
                "--storage",
                "local",
            ]);
            self.assert_git_clean();
            self.assert_no_transaction_residue();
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

        fn git_status_bytes(&self) -> Vec<u8> {
            let output = self.git(&["status", "--porcelain=v1", "-z", "--untracked-files=all"]);
            assert!(output.status.success());
            output.stdout
        }

        fn assert_git_clean(&self) {
            assert_eq!(self.git_status_bytes(), b"");
        }

        fn assert_no_transaction_residue(&self) {
            let tx_root = self.vault.join(".rem/tx");
            let entries = fs::read_dir(&tx_root)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<Vec<_>>();
            assert!(
                entries.is_empty(),
                "transaction residue remained after rejection: {entries:?}"
            );
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    struct DraftFixture {
        project: TempProject,
        batch_id: String,
        conflict_evidence: Vec<(String, String)>,
        batch_manifest: PathBuf,
        item_paths: Vec<PathBuf>,
        history_paths: Vec<PathBuf>,
        duplicate_body: String,
    }

    impl DraftFixture {
        fn new(name: &str) -> Self {
            let project = TempProject::new(name);
            project.init();

            let duplicate_body =
                "# Shared immutable procedure\nAlways preserve both original source records."
                    .to_string();
            project.rem_ok(&["add", "--short", &duplicate_body]);
            project.rem_ok(&["add", "--short", &duplicate_body]);
            project.rem_ok(&[
                "add",
                "--long",
                "# Shell preference 2025\n@fact User | PREFERS | Bash | valid_from=2025-01-01",
            ]);
            project.rem_ok(&[
                "add",
                "--long",
                "# Shell preference 2026\n@fact User | PREFERS | Zsh | valid_from=2026-01-01",
            ]);

            let conflicts = project.rem_ok(&["conflict", "list"]);
            let conflict_ids = conflict_ids(&conflicts);
            assert_eq!(conflict_ids.len(), 2, "unexpected conflicts:\n{conflicts}");
            let conflict_evidence = conflict_ids
                .iter()
                .map(|conflict_id| {
                    let shown = project.rem_ok(&["conflict", "show", conflict_id]);
                    (conflict_id.clone(), scalar(&shown, "evidence_hash"))
                })
                .collect::<Vec<_>>();

            let created = project.rem_ok(&["conflict", "batch", "create", "--all-open"]);
            let batch_id = created_batch_id(&created);
            assert!(
                created.contains("items=2"),
                "unexpected create output: {created}"
            );
            project.assert_git_clean();

            let batch_dir = project.vault.join("conflicts/batches").join(&batch_id);
            let batch_manifest = batch_dir.join("batch.md");
            let item_paths = conflict_ids
                .iter()
                .map(|id| batch_dir.join("items").join(format!("{id}.md")))
                .collect::<Vec<_>>();
            let history_paths = markdown_files_recursive(&project.vault.join("conflicts/history"));
            assert_eq!(item_paths.len(), 2);
            assert_eq!(history_paths.len(), 2);

            Self {
                project,
                batch_id,
                conflict_evidence,
                batch_manifest,
                item_paths,
                history_paths,
                duplicate_body,
            }
        }

        fn valid_manifest(&self) -> String {
            recommendation_manifest(&self.batch_id, &self.conflict_evidence)
        }

        fn snapshot(&self) -> SecuritySnapshot {
            SecuritySnapshot {
                head: self.project.head(),
                git_status: self.project.git_status_bytes(),
                index: fs::read(self.project.vault.join(".rem/cache/index.sqlite")).unwrap(),
                batches: snapshot_tree(&self.project.vault.join("conflicts/batches")),
                history: snapshot_tree(&self.project.vault.join("conflicts/history")),
                sources: snapshot_tree(&self.project.vault.join("memories")),
            }
        }

        fn assert_rejected_preserving(&self, args: &[&str], expected: &[&str]) -> String {
            let before = self.snapshot();
            let output = self.project.rem(args);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success(),
                "command unexpectedly succeeded: {args:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            let combined = format!("{stdout}\n{stderr}");
            assert!(
                expected.iter().any(|needle| combined.contains(needle)),
                "rejection for {args:?} did not contain any of {expected:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert_eq!(
                self.snapshot(),
                before,
                "failed command changed HEAD/index/batch item/history/source state: {args:?}"
            );
            self.project.assert_no_transaction_residue();
            combined
        }

        fn assert_manifest_rejected(&self, path: &Path, expected: &[&str]) -> String {
            self.assert_rejected_preserving(
                &[
                    "conflict",
                    "batch",
                    "recommend",
                    &self.batch_id,
                    "--file",
                    path.to_str().unwrap(),
                ],
                expected,
            )
        }
    }

    #[test]
    fn recommendation_manifest_file_type_size_encoding_and_toml_fail_closed() {
        let fixture = DraftFixture::new("manifest-files");
        let manifest = fixture.project.root.join("recommendations.toml");

        fs::write(&manifest, b"\xff\xfe\xfd").unwrap();
        fixture.assert_manifest_rejected(
            &manifest,
            &["is not valid UTF-8", "stream did not contain valid UTF-8"],
        );

        fs::write(&manifest, "version = [ this is not TOML").unwrap();
        fixture.assert_manifest_rejected(&manifest, &["invalid recommendation TOML"]);

        fs::write(&manifest, vec![b'x'; 1024 * 1024 + 1]).unwrap();
        fixture.assert_manifest_rejected(&manifest, &["exceeds 1048576 bytes"]);

        fs::remove_file(&manifest).unwrap();
        fs::create_dir(&manifest).unwrap();
        fixture.assert_manifest_rejected(&manifest, &["must be a regular file"]);
        fs::remove_dir(&manifest).unwrap();

        let target = fixture.project.root.join("real-recommendations.toml");
        fs::write(&target, fixture.valid_manifest()).unwrap();
        symlink(&target, &manifest).unwrap();
        fixture.assert_manifest_rejected(&manifest, &["must be a regular file"]);
        fs::remove_file(&manifest).unwrap();

        let mkfifo = Command::new("mkfifo").arg(&manifest).output();
        match mkfifo {
            Ok(output) if output.status.success() => {
                fixture.assert_manifest_rejected(&manifest, &["must be a regular file"]);
                fs::remove_file(&manifest).unwrap();
            }
            Ok(output) => eprintln!(
                "skipping FIFO manifest case because mkfifo failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
            Err(error) => {
                eprintln!("skipping FIFO manifest case because mkfifo is unavailable: {error}")
            }
        }
    }

    #[test]
    fn recommendation_schema_ids_human_injection_and_stale_hash_fail_closed() {
        let fixture = DraftFixture::new("manifest-schema");
        let manifest = fixture.project.root.join("recommendations.toml");
        let valid = fixture.valid_manifest();
        let first_id = &fixture.conflict_evidence[0].0;

        fs::write(
            &manifest,
            valid.replacen(
                "recommended_by = \"fixture-llm\"",
                "recommended_by = \"fixture-llm\"\nhuman_decided_by = \"forged-human\"",
                1,
            ),
        )
        .unwrap();
        fixture.assert_manifest_rejected(&manifest, &["invalid recommendation TOML"]);

        fs::write(
            &manifest,
            valid.replacen(
                "recommended_by = \"fixture-llm\"",
                "recommended_by = \"fixture-llm\"\nunknown_policy = \"accept-all\"",
                1,
            ),
        )
        .unwrap();
        fixture.assert_manifest_rejected(&manifest, &["invalid recommendation TOML"]);

        let duplicate_block = recommendation_block(
            &fixture.conflict_evidence[0].0,
            &fixture.conflict_evidence[0].1,
        );
        fs::write(&manifest, format!("{valid}{duplicate_block}")).unwrap();
        fixture.assert_manifest_rejected(&manifest, &["duplicate recommendation"]);

        let unknown_id = format!("conflict-sha256-{}", "a".repeat(64));
        let unknown = valid.replacen(first_id, &unknown_id, 1);
        fs::write(&manifest, unknown).unwrap();
        fixture.assert_manifest_rejected(&manifest, &["outside batch"]);

        let traversal = valid.replacen(first_id, "../../memories/short/escape", 1);
        fs::write(&manifest, traversal).unwrap();
        fixture.assert_manifest_rejected(&manifest, &["outside batch"]);

        let traversal_batch = valid.replacen(
            &format!("batch_id = \"{}\"", fixture.batch_id),
            "batch_id = \"../../other-batch\"",
            1,
        );
        fs::write(&manifest, traversal_batch).unwrap();
        fixture.assert_manifest_rejected(&manifest, &["does not match"]);

        fs::write(&manifest, &valid).unwrap();
        fixture.assert_rejected_preserving(
            &[
                "conflict",
                "batch",
                "recommend",
                "../../other-batch",
                "--file",
                manifest.to_str().unwrap(),
            ],
            &["batch id", "invalid prefix"],
        );

        let stale_hash = format!("evidence-sha256-{}", "f".repeat(64));
        let stale = valid.replacen(&fixture.conflict_evidence[1].1, &stale_hash, 1);
        fs::write(&manifest, stale).unwrap();
        fixture.assert_manifest_rejected(&manifest, &["is stale"]);

        let injected_item_field = valid.replacen(
            "decision = \"keep-both\"",
            "decision = \"keep-both\"\nhuman_revision = 1",
            1,
        );
        fs::write(&manifest, injected_item_field).unwrap();
        fixture.assert_manifest_rejected(&manifest, &["invalid recommendation TOML"]);
    }

    #[test]
    fn recommendation_file_inside_dirty_vault_is_never_absorbed_into_batch_commit() {
        let fixture = DraftFixture::new("dirty-vault-manifest");
        let manifest = fixture.project.vault.join("recommendations.toml");
        fs::write(&manifest, fixture.valid_manifest()).unwrap();
        assert!(
            String::from_utf8_lossy(&fixture.project.git_status_bytes())
                .contains("recommendations.toml")
        );

        fixture.assert_manifest_rejected(&manifest, &["aborted due to external vault changes"]);
        assert_eq!(
            fs::read_to_string(&manifest).unwrap(),
            fixture.valid_manifest()
        );
        fs::remove_file(&manifest).unwrap();
        fixture.project.assert_git_clean();
    }

    #[test]
    fn batch_detects_real_post_snapshot_overlap_before_reading_recommendations() {
        let fixture = DraftFixture::new("real-stale-evidence");
        fixture
            .project
            .rem_ok(&["add", "--short", &fixture.duplicate_body]);
        fixture.project.assert_git_clean();

        let manifest = fixture.project.root.join("recommendations.toml");
        fs::write(&manifest, fixture.valid_manifest()).unwrap();
        fixture.assert_manifest_rejected(&manifest, &["is stale"]);
    }

    #[test]
    fn ledger_item_and_history_symlinks_are_rejected_without_repair_or_mutation() {
        let fixture = DraftFixture::new("ledger-symlinks");
        let item_path = &fixture.item_paths[0];
        let item_raw = fs::read(item_path).unwrap();
        let external_item = fixture.project.root.join("item-copy.md");
        fs::write(&external_item, &item_raw).unwrap();
        fs::remove_file(item_path).unwrap();
        symlink(&external_item, item_path).unwrap();
        fixture.assert_rejected_preserving(
            &["rebuild"],
            &["must not be a symlink", "must be a regular file"],
        );
        fs::remove_file(item_path).unwrap();
        fs::write(item_path, item_raw).unwrap();
        fixture.project.assert_git_clean();

        let history_path = &fixture.history_paths[0];
        let history_raw = fs::read(history_path).unwrap();
        let external_history = fixture.project.root.join("history-copy.md");
        fs::write(&external_history, &history_raw).unwrap();
        fs::remove_file(history_path).unwrap();
        symlink(&external_history, history_path).unwrap();
        fixture.assert_rejected_preserving(&["rebuild"], &["must not be a symlink"]);
        fs::remove_file(history_path).unwrap();
        fs::write(history_path, history_raw).unwrap();
        fixture.project.assert_git_clean();
    }

    #[test]
    fn ledger_content_address_and_manifest_id_attacks_fail_closed() {
        let fixture = DraftFixture::new("ledger-content-address");
        let history_path = &fixture.history_paths[0];
        let history_raw = fs::read(history_path).unwrap();
        let wrong_name = history_path
            .parent()
            .unwrap()
            .join(format!("event-sha256-{}.md", "0".repeat(64)));
        fs::write(&wrong_name, &history_raw).unwrap();
        fixture.assert_rejected_preserving(&["rebuild"], &["content-addressed path"]);
        fs::remove_file(&wrong_name).unwrap();
        fixture.project.assert_git_clean();

        let wrong_conflict_dir = fixture
            .project
            .vault
            .join("conflicts/history")
            .join(format!("conflict-sha256-{}", "b".repeat(64)));
        fs::create_dir(&wrong_conflict_dir).unwrap();
        let misplaced = wrong_conflict_dir.join(history_path.file_name().unwrap());
        fs::write(&misplaced, &history_raw).unwrap();
        fixture.assert_rejected_preserving(&["rebuild"], &["content-addressed path"]);
        fs::remove_dir_all(&wrong_conflict_dir).unwrap();
        fixture.project.assert_git_clean();

        let batch_raw = fs::read_to_string(&fixture.batch_manifest).unwrap();
        let conflict_ids_line = batch_raw
            .lines()
            .find(|line| line.starts_with("conflict_ids: "))
            .unwrap();
        let first_id = &fixture.conflict_evidence[0].0;
        let duplicated_ids = batch_raw.replacen(
            conflict_ids_line,
            &format!(
                "{}{}]",
                conflict_ids_line.strip_suffix(']').unwrap(),
                format_args!(", {first_id}")
            ),
            1,
        );
        fs::write(&fixture.batch_manifest, duplicated_ids).unwrap();
        fixture.assert_rejected_preserving(&["rebuild"], &["must not contain duplicates"]);
        fs::write(&fixture.batch_manifest, &batch_raw).unwrap();
        fixture.project.assert_git_clean();

        let traversal_ids = batch_raw.replacen(first_id, "../../history/escape", 1);
        fs::write(&fixture.batch_manifest, traversal_ids).unwrap();
        fixture.assert_rejected_preserving(
            &["rebuild"],
            &["invalid prefix", "must use 16 hex digits"],
        );
        fs::write(&fixture.batch_manifest, batch_raw).unwrap();
        fixture.project.assert_git_clean();
    }

    fn recommendation_manifest(batch_id: &str, evidence: &[(String, String)]) -> String {
        let mut manifest =
            format!("version = 1\nbatch_id = \"{batch_id}\"\nrecommended_by = \"fixture-llm\"\n");
        for (conflict_id, evidence_hash) in evidence {
            manifest.push_str(&recommendation_block(conflict_id, evidence_hash));
        }
        manifest
    }

    fn recommendation_block(conflict_id: &str, evidence_hash: &str) -> String {
        format!(
            "\n[[recommendations]]\nconflict_id = \"{conflict_id}\"\nevidence_hash = \"{evidence_hash}\"\ndecision = \"keep-both\"\nreason = \"advisory only\"\nrisk = \"normal\"\n"
        )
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
            .unwrap_or_else(|| panic!("missing batch id in {output:?}"))
            .to_string()
    }

    fn scalar(output: &str, key: &str) -> String {
        output
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key}: ")))
            .unwrap_or_else(|| panic!("missing scalar {key:?} in {output:?}"))
            .to_string()
    }

    fn markdown_files_recursive(root: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                let metadata = fs::symlink_metadata(&path).unwrap();
                if metadata.is_dir() {
                    pending.push(path);
                } else if metadata.is_file()
                    && path.extension().is_some_and(|extension| extension == "md")
                {
                    files.push(path);
                }
            }
        }
        files.sort();
        files
    }

    fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, NodeSnapshot> {
        let mut snapshot = BTreeMap::new();
        snapshot_node(root, root, &mut snapshot);
        snapshot
    }

    fn snapshot_node(root: &Path, path: &Path, snapshot: &mut BTreeMap<PathBuf, NodeSnapshot>) {
        let metadata = fs::symlink_metadata(path).unwrap();
        let relative = path.strip_prefix(root).unwrap().to_path_buf();
        let node = if metadata.file_type().is_symlink() {
            NodeSnapshot::Symlink(fs::read_link(path).unwrap())
        } else if metadata.is_dir() {
            NodeSnapshot::Directory
        } else if metadata.is_file() {
            NodeSnapshot::File(fs::read(path).unwrap())
        } else {
            NodeSnapshot::Other
        };
        snapshot.insert(relative, node);
        if metadata.is_dir() {
            let mut children = fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<Vec<_>>();
            children.sort();
            for child in children {
                snapshot_node(root, &child, snapshot);
            }
        }
    }
}
