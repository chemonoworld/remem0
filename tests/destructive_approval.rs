use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

static PROJECT_NONCE: AtomicU64 = AtomicU64::new(0);

struct TempProject {
    root: PathBuf,
    rem_home: PathBuf,
    vault: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let nonce = PROJECT_NONCE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "rem-destructive-approval-{name}-{}-{timestamp}-{nonce}",
            std::process::id()
        ));
        let rem_home = root.join("home");
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();

        let project = Self {
            root,
            rem_home,
            vault,
        };
        project.git_ok(&["init"]);
        project.git_ok(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example/rem-destructive-approval.git",
        ]);
        project.rem_ok(&[
            "init",
            "--root",
            path_str(&project.vault),
            "--storage",
            "local",
        ]);
        project.assert_clean();
        project
    }

    fn rem(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_owned(&self, args: &[String]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rem"))
            .env("REM_HOME", &self.rem_home)
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn rem_ok(&self, args: &[&str]) -> String {
        successful_output(args, self.rem(args))
    }

    fn rem_ok_owned(&self, args: &[String]) -> String {
        successful_output(args, self.rem_owned(args))
    }

    fn rem_err_owned(&self, args: &[String]) -> String {
        let output = self.rem_owned(args);
        assert!(
            !output.status.success(),
            "command unexpectedly succeeded: {args:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stderr).to_string()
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
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_string()
    }

    fn status(&self) -> String {
        self.git_ok(&["status", "--short", "--untracked-files=all"])
    }

    fn assert_clean(&self) {
        assert_eq!(self.status(), "", "test fixture should be Git-clean");
    }

    fn add_memory(&self, title: &str, critical: bool) -> String {
        let body = format!("# {title}\noriginal body for {title}");
        let output = if critical {
            self.rem_ok(&["add", "--short", "--tag", "critical", &body])
        } else {
            self.rem_ok(&["add", "--short", &body])
        };
        let id = output.split_whitespace().last().unwrap().to_string();
        assert!(self.active_path(&id).is_file());
        self.assert_clean();
        id
    }

    fn active_path(&self, id: &str) -> PathBuf {
        self.vault.join(format!("memories/short/{id}.md"))
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Debug, Eq, PartialEq)]
struct SourceSnapshot {
    head: String,
    status: String,
    path: PathBuf,
    bytes: Vec<u8>,
}

impl SourceSnapshot {
    fn capture(project: &TempProject, id: &str) -> Self {
        let path = project.active_path(id);
        Self {
            head: project.head(),
            status: project.status(),
            bytes: fs::read(&path).unwrap(),
            path,
        }
    }

    fn assert_unchanged(&self, project: &TempProject) {
        assert_eq!(project.head(), self.head, "a rejected command changed HEAD");
        assert_eq!(
            project.status(),
            self.status,
            "a rejected command changed the working tree"
        );
        assert_eq!(
            fs::read(&self.path).unwrap(),
            self.bytes,
            "a rejected command changed its source memory"
        );
    }
}

fn successful_output<T: std::fmt::Debug>(args: T, output: Output) -> String {
    if !output.status.success() {
        panic!(
            "command failed: {args:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8(output.stdout).unwrap()
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn short_prefix(id: &str) -> &str {
    &id[..id.len().min(12)]
}

fn assert_critical_rejections<F>(
    project: &TempProject,
    id: &str,
    command: &str,
    wrong_command: &str,
    mut command_args: F,
) where
    F: FnMut(Option<&str>) -> Vec<String>,
{
    let exact = format!("{command}:{id}");
    let attempts = [
        None,
        Some(format!("{command}:{}", short_prefix(id))),
        Some(format!("{wrong_command}:{id}")),
    ];

    for approval in attempts {
        let before = SourceSnapshot::capture(project, id);
        let args = command_args(approval.as_deref());
        let error = project.rem_err_owned(&args);
        assert!(
            error.contains(&format!("requires --approve-critical {exact}")),
            "unexpected approval error for {args:?}: {error}"
        );
        before.assert_unchanged(project);
    }
}

fn with_approval(command: &str, approval: Option<&str>, tail: &[&str]) -> Vec<String> {
    let mut args = vec![command.to_string()];
    if let Some(approval) = approval {
        args.extend(["--approve-critical".to_string(), approval.to_string()]);
    }
    args.extend(tail.iter().map(|value| (*value).to_string()));
    args
}

#[test]
fn critical_direct_mutations_require_command_and_exact_id() {
    let project = TempProject::new("direct-mutations");

    let update_id = project.add_memory("CriticalUpdate", true);
    assert_critical_rejections(&project, &update_id, "update", "append", |approval| {
        with_approval(
            "update",
            approval,
            &[&update_id, "# CriticalUpdate\napproved update"],
        )
    });
    let update_head = project.head();
    project.rem_ok_owned(&with_approval(
        "update",
        Some(&format!("update:{update_id}")),
        &[&update_id, "# CriticalUpdate\napproved update"],
    ));
    assert_ne!(project.head(), update_head);
    assert!(
        project
            .rem_ok(&["show", &update_id])
            .contains("approved update")
    );
    project.assert_clean();

    let append_id = project.add_memory("CriticalAppend", true);
    assert_critical_rejections(&project, &append_id, "append", "update", |approval| {
        with_approval("append", approval, &[&append_id, "approved append"])
    });
    let append_head = project.head();
    project.rem_ok_owned(&with_approval(
        "append",
        Some(&format!("append:{append_id}")),
        &[&append_id, "approved append"],
    ));
    assert_ne!(project.head(), append_head);
    assert!(
        project
            .rem_ok(&["show", &append_id])
            .contains("approved append")
    );
    project.assert_clean();

    let edit_id = project.add_memory("CriticalEditOriginal", true);
    #[cfg(unix)]
    let editor_command = {
        let editor = project.root.join("portable-test-editor.sh");
        fs::write(
            &editor,
            "#!/bin/sh\nsed 's/CriticalEditOriginal/CriticalEditApproved/g' \"$1\" > \"$1.rem-edit\" || exit 1\ncat \"$1.rem-edit\" > \"$1\" || exit 1\nrm \"$1.rem-edit\"\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&editor).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&editor, permissions).unwrap();
        editor.display().to_string()
    };
    #[cfg(not(unix))]
    let editor_command = "sed -i s/CriticalEditOriginal/CriticalEditApproved/g".to_string();
    project.rem_ok(&["config", "set", "editor", &editor_command]);
    assert_critical_rejections(&project, &edit_id, "edit", "update", |approval| {
        with_approval("edit", approval, &[&edit_id])
    });
    let edit_head = project.head();
    project.rem_ok_owned(&with_approval(
        "edit",
        Some(&format!("edit:{edit_id}")),
        &[&edit_id],
    ));
    assert_ne!(project.head(), edit_head);
    assert!(
        project
            .rem_ok(&["show", &edit_id])
            .contains("CriticalEditApproved")
    );
    project.assert_clean();

    let supersede_id = project.add_memory("CriticalSupersede", true);
    assert_critical_rejections(&project, &supersede_id, "supersede", "update", |approval| {
        with_approval(
            "supersede",
            approval,
            &[&supersede_id, "# Replacement\napproved supersede"],
        )
    });
    let supersede_head = project.head();
    let output = project.rem_ok_owned(&with_approval(
        "supersede",
        Some(&format!("supersede:{supersede_id}")),
        &[&supersede_id, "# Replacement\napproved supersede"],
    ));
    assert_ne!(project.head(), supersede_head);
    assert!(output.contains(&format!("superseded {supersede_id} with ")));
    assert!(
        project
            .rem_ok(&["show", &supersede_id])
            .contains("status: superseded")
    );
    project.assert_clean();

    let archive_id = project.add_memory("CriticalArchive", true);
    assert_critical_rejections(&project, &archive_id, "delete", "update", |approval| {
        with_approval("delete", approval, &[&archive_id])
    });
    let archive_head = project.head();
    project.rem_ok_owned(&with_approval(
        "delete",
        Some(&format!("delete:{archive_id}")),
        &[&archive_id],
    ));
    assert_ne!(project.head(), archive_head);
    assert!(!project.active_path(&archive_id).exists());
    assert!(
        project
            .vault
            .join(format!("archive/{archive_id}.md"))
            .is_file()
    );
    assert!(
        project
            .rem_ok(&["show", &archive_id])
            .contains("status: archived")
    );
    project.assert_clean();

    let promote_id = project.add_memory("CriticalPromote", true);
    assert_critical_rejections(&project, &promote_id, "promote", "update", |approval| {
        with_approval(
            "promote",
            approval,
            &[&promote_id, "# Promoted\napproved promotion"],
        )
    });
    let promote_head = project.head();
    let output = project.rem_ok_owned(&with_approval(
        "promote",
        Some(&format!("promote:{promote_id}")),
        &[&promote_id, "# Promoted\napproved promotion"],
    ));
    assert_ne!(project.head(), promote_head);
    let promoted_id = output.split_whitespace().last().unwrap();
    assert_ne!(promoted_id, promote_id);
    assert!(
        project
            .vault
            .join(format!("memories/long/{promoted_id}.md"))
            .is_file()
    );
    project.assert_clean();
}

#[test]
fn critical_hard_delete_requires_both_exact_approvals() {
    let project = TempProject::new("hard-delete");
    let id = project.add_memory("CriticalHardDelete", true);
    let before = SourceSnapshot::capture(&project, &id);
    let critical = format!("delete:{id}");

    for hard_approval in [None, Some(short_prefix(&id))] {
        let mut args = vec![
            "delete".to_string(),
            "--hard".to_string(),
            "--approve-critical".to_string(),
            critical.clone(),
        ];
        if let Some(hard_approval) = hard_approval {
            args.extend([
                "--approve-hard-delete".to_string(),
                hard_approval.to_string(),
            ]);
        }
        args.push(id.clone());
        let error = project.rem_err_owned(&args);
        assert!(error.contains(&format!("hard delete requires --approve-hard-delete {id}")));
        before.assert_unchanged(&project);
    }

    for critical_approval in [
        None,
        Some(format!("delete:{}", short_prefix(&id))),
        Some(format!("update:{id}")),
    ] {
        let mut args = vec![
            "delete".to_string(),
            "--hard".to_string(),
            "--approve-hard-delete".to_string(),
            id.clone(),
        ];
        if let Some(critical_approval) = critical_approval {
            args.extend(["--approve-critical".to_string(), critical_approval]);
        }
        args.push(id.clone());
        let error = project.rem_err_owned(&args);
        assert!(error.contains(&format!("requires --approve-critical delete:{id}")));
        before.assert_unchanged(&project);
    }

    let args = vec![
        "delete".to_string(),
        "--hard".to_string(),
        "--approve-hard-delete".to_string(),
        id.clone(),
        "--approve-critical".to_string(),
        critical,
        id.clone(),
    ];
    let output = project.rem_ok_owned(&args);
    assert!(output.contains(&format!("deleted {id}")));
    assert!(!before.path.exists());
    assert_ne!(project.head(), before.head);
    project.assert_clean();
}

#[test]
fn noncritical_memory_rejects_unneeded_critical_approval() {
    let project = TempProject::new("noncritical");
    let id = project.add_memory("OrdinaryMemory", false);
    let before = SourceSnapshot::capture(&project, &id);
    let args = with_approval(
        "update",
        Some(&format!("update:{id}")),
        &[&id, "# OrdinaryMemory\nshould not be written"],
    );

    let error = project.rem_err_owned(&args);
    assert!(
        error.contains(
            "--approve-critical is only valid for the exact critical memory being mutated"
        )
    );
    before.assert_unchanged(&project);
}

#[test]
fn restore_external_requires_command_and_exact_target_before_preprocessing() {
    let project = TempProject::new("restore-mutation");
    let id = project.add_memory("CriticalRestore", true);
    let source_before = SourceSnapshot::capture(&project, &id);
    let scratch = project.vault.join("unrelated-dirty.md");
    fs::write(&scratch, "must survive rejected approval\n").unwrap();
    let dirty_status = project.status();
    let critical = format!("update:{id}");

    for restore_approval in [
        None,
        Some(format!("update:{}", short_prefix(&id))),
        Some(format!("append:{id}")),
    ] {
        let mut args = vec![
            "update".to_string(),
            "--restore-external".to_string(),
            "--approve-critical".to_string(),
            critical.clone(),
        ];
        if let Some(restore_approval) = restore_approval {
            args.extend(["--approve-restore-external".to_string(), restore_approval]);
        }
        args.extend([
            id.clone(),
            "# CriticalRestore\napproved after restore".to_string(),
        ]);

        let error = project.rem_err_owned(&args);
        assert!(error.contains(&format!(
            "--restore-external requires --approve-restore-external update:{id}"
        )));
        assert_eq!(project.head(), source_before.head);
        assert_eq!(fs::read(&source_before.path).unwrap(), source_before.bytes);
        assert_eq!(project.status(), dirty_status);
        assert_eq!(
            fs::read_to_string(&scratch).unwrap(),
            "must survive rejected approval\n"
        );
    }

    let args = vec![
        "update".to_string(),
        "--restore-external".to_string(),
        "--approve-restore-external".to_string(),
        format!("update:{id}"),
        "--approve-critical".to_string(),
        critical,
        id.clone(),
        "# CriticalRestore\napproved after restore".to_string(),
    ];
    project.rem_ok_owned(&args);
    assert!(!scratch.exists());
    assert_ne!(project.head(), source_before.head);
    assert!(
        project
            .rem_ok(&["show", &id])
            .contains("approved after restore")
    );
    project.assert_clean();
}

#[test]
fn commit_restore_requires_exact_vault_target_and_preserves_dirty_file_on_rejection() {
    let project = TempProject::new("restore-commit");
    let scratch = project.vault.join("scratch.md");
    fs::write(&scratch, "preserve until exact approval\n").unwrap();
    let head = project.head();
    let status = project.status();
    let exact = format!("commit:{}", project.vault.display());

    for approval in [
        None,
        Some(format!("commit:{}", project.root.display())),
        Some(format!("update:{}", project.vault.display())),
    ] {
        let mut args = vec![
            "commit".to_string(),
            "--non-interactive".to_string(),
            "--restore-external".to_string(),
        ];
        if let Some(approval) = approval {
            args.extend(["--approve-restore-external".to_string(), approval]);
        }
        let error = project.rem_err_owned(&args);
        assert!(error.contains(&format!(
            "--restore-external requires --approve-restore-external {exact}"
        )));
        assert_eq!(project.head(), head);
        assert_eq!(project.status(), status);
        assert_eq!(
            fs::read_to_string(&scratch).unwrap(),
            "preserve until exact approval\n"
        );
    }

    let output = project.rem_ok_owned(&[
        "commit".to_string(),
        "--non-interactive".to_string(),
        "--restore-external".to_string(),
        "--approve-restore-external".to_string(),
        exact,
    ]);
    assert!(output.contains("nothing to commit"));
    assert!(!scratch.exists());
    assert_eq!(project.head(), head);
    project.assert_clean();
}

#[test]
fn commit_requires_every_original_critical_id_even_after_tag_removal_or_deletion() {
    let project = TempProject::new("commit-critical-set");
    let changed_id = project.add_memory("ChangedCritical", true);
    let untagged_id = project.add_memory("UntaggedCritical", true);
    let deleted_id = project.add_memory("DeletedCritical", true);
    let changed_path = project.active_path(&changed_id);
    let untagged_path = project.active_path(&untagged_id);
    let deleted_path = project.active_path(&deleted_id);

    let mut changed = fs::read_to_string(&changed_path).unwrap();
    changed.push_str("\nexternal critical change\n");
    fs::write(&changed_path, &changed).unwrap();

    let tagged = fs::read_to_string(&untagged_path).unwrap();
    let untagged = tagged.replace("tags: [critical]", "tags: []");
    assert_ne!(untagged, tagged, "fixture failed to remove critical tag");
    fs::write(&untagged_path, &untagged).unwrap();
    fs::remove_file(&deleted_path).unwrap();

    let head = project.head();
    let dirty_status = project.status();
    let required = [
        format!("commit:{changed_id}"),
        format!("commit:{untagged_id}"),
        format!("commit:{deleted_id}"),
    ];

    let attempts = [
        Vec::new(),
        vec![required[0].clone()],
        vec![
            required[0].clone(),
            required[1].clone(),
            format!("commit:{}", short_prefix(&deleted_id)),
        ],
        vec![
            required[0].clone(),
            required[1].clone(),
            format!("update:{deleted_id}"),
        ],
    ];
    for approvals in attempts {
        let mut args = vec![
            "commit".to_string(),
            "--non-interactive".to_string(),
            "--accept-external".to_string(),
        ];
        for approval in approvals {
            args.extend(["--approve-critical".to_string(), approval]);
        }
        let error = project.rem_err_owned(&args);
        assert!(error.contains(
            "external critical memory changes require exactly these --approve-critical values"
        ));
        for token in &required {
            assert!(
                error.contains(token),
                "missing required token {token}: {error}"
            );
        }
        assert_eq!(project.head(), head);
        assert_eq!(project.status(), dirty_status);
        assert_eq!(fs::read_to_string(&changed_path).unwrap(), changed);
        assert_eq!(fs::read_to_string(&untagged_path).unwrap(), untagged);
        assert!(!deleted_path.exists());
    }

    let mut args = vec![
        "commit".to_string(),
        "--non-interactive".to_string(),
        "--accept-external".to_string(),
    ];
    for approval in required.iter().rev() {
        args.extend(["--approve-critical".to_string(), approval.clone()]);
    }
    let output = project.rem_ok_owned(&args);
    assert!(output.contains("committed "));
    assert_ne!(project.head(), head);
    assert!(!deleted_path.exists());
    assert!(
        fs::read_to_string(&untagged_path)
            .unwrap()
            .contains("tags: []")
    );
    project.assert_clean();
}

#[test]
fn commit_rejects_critical_approval_when_only_noncritical_files_changed() {
    let project = TempProject::new("commit-noncritical");
    let id = project.add_memory("OrdinaryExternal", false);
    let path = project.active_path(&id);
    let mut body = fs::read_to_string(&path).unwrap();
    body.push_str("\nexternal noncritical change\n");
    fs::write(&path, &body).unwrap();
    let head = project.head();
    let status = project.status();
    let args = vec![
        "commit".to_string(),
        "--non-interactive".to_string(),
        "--accept-external".to_string(),
        "--approve-critical".to_string(),
        format!("commit:{id}"),
    ];

    let error = project.rem_err_owned(&args);
    assert!(error.contains(
        "external critical memory changes require exactly these --approve-critical values: none"
    ));
    assert_eq!(project.head(), head);
    assert_eq!(project.status(), status);
    assert_eq!(fs::read_to_string(path).unwrap(), body);
}
