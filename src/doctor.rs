use std::{fmt, fs, path::Path};

use color_eyre::eyre::Result;
use rusqlite::OpenFlags;

use crate::{
    config::StorageMode, conflict, device, git_history, index, search, semantic, transaction,
    vector, workspace::Workspace,
};

#[derive(Clone, Debug)]
pub struct DoctorFinding {
    pub level: DoctorLevel,
    pub message: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DoctorLevel {
    Ok,
    Warn,
}

impl fmt::Display for DoctorLevel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
        })
    }
}

pub fn run(workspace: &Workspace, _storage: StorageMode) -> Result<Vec<DoctorFinding>> {
    let mut findings = Vec::new();
    match transaction::git_version() {
        Ok(version) => findings.push(ok(format!(
            "Git version supports controlled hooks: {version}"
        ))),
        Err(err) => findings.push(warn(format!("Git version is unsupported: {err}"))),
    }
    let device_label = device::current_label();
    if device_label == device::UNDEFINED_LABEL {
        findings.push(warn(
            "device label is UNDEFINED; the native machine identity is unavailable or invalid"
                .to_string(),
        ));
    } else {
        findings.push(ok(format!("device label: {device_label}")));
    }
    check_dir(&mut findings, workspace.root(), "vault root");
    check_dir(&mut findings, &workspace.short_dir(), "memories/short");
    check_dir(&mut findings, &workspace.long_dir(), "memories/long");
    check_dir(&mut findings, &workspace.policies_dir(), "policies");
    check_dir(&mut findings, &workspace.archive_dir(), "archive");
    check_dir(&mut findings, &workspace.cache_dir(), ".rem/cache");
    check_dir(
        &mut findings,
        &workspace.recovery_conflicts_dir(),
        ".rem/recovery-conflicts",
    );
    check_dir(
        &mut findings,
        &workspace.retained_quarantines_dir(),
        ".rem/retained-quarantines",
    );

    for policy in ["short.md", "long.md", "promote.md"] {
        let path = workspace.policies_dir().join(policy);
        if path.exists() {
            findings.push(ok(format!("policy exists: {}", path.display())));
        } else {
            findings.push(warn(format!("missing policy: {}", path.display())));
        }
    }

    if workspace.index_path().exists() {
        findings.push(ok(format!(
            "index exists: {}",
            workspace.index_path().display()
        )));
        match index::diagnostics_count(workspace) {
            Ok(0) => findings.push(ok("index diagnostics are clean".to_string())),
            Ok(diagnostics) => {
                findings.push(warn(format!("index has {diagnostics} diagnostics")));
            }
            Err(err) => {
                findings.push(warn(format!(
                    "index is unreadable; run `rem rebuild`: {err}"
                )));
            }
        }
        match search_index_info(workspace) {
            Ok(Some(info)) => findings.push(ok(format!(
                "BM25 cache ready active_documents={}",
                info.active_documents
            ))),
            Ok(None) => findings.push(warn(
                "BM25 cache schema missing or stale; run `rem rebuild`".to_string(),
            )),
            Err(err) => findings.push(warn(format!(
                "BM25 cache is unreadable; run `rem rebuild`: {err}"
            ))),
        }
        match vector_index_info(workspace) {
            Ok(Some(info)) => findings.push(ok(format!(
                "vector cache ready tokenizer={} active_documents={} terms={}",
                info.tokenizer_version, info.active_documents, info.terms
            ))),
            Ok(None) => findings.push(warn(
                "vector cache schema missing; run `rem rebuild`".to_string(),
            )),
            Err(err) => findings.push(warn(format!(
                "vector cache is unreadable; run `rem rebuild`: {err}"
            ))),
        }
        match semantic_counts(workspace) {
            Ok(Some((entities, episodes, facts))) => findings.push(ok(format!(
                "semantic cache ready entities={entities} episodes={episodes} facts={facts}"
            ))),
            Ok(None) => findings.push(warn(
                "semantic cache schema missing; run `rem rebuild`".to_string(),
            )),
            Err(err) => findings.push(warn(format!(
                "semantic cache is unreadable; run `rem rebuild`: {err}"
            ))),
        }
        match conflict_count(workspace) {
            Ok(Some(0)) => findings.push(ok("semantic conflicts are clear".to_string())),
            Ok(Some(conflicts)) => findings.push(warn(format!(
                "semantic conflicts pending: {conflicts}; run `rem conflict list`"
            ))),
            Ok(None) => findings.push(warn(
                "semantic conflict cache schema missing; run `rem rebuild`".to_string(),
            )),
            Err(err) => findings.push(warn(format!(
                "semantic conflict cache is unreadable; run `rem rebuild`: {err}"
            ))),
        }
        match git_history::inspect_workspace(workspace) {
            Ok(Some(info)) => findings.push(ok(format!(
                "commit device cache ready commits={} devices={} undefined={}",
                info.commits, info.devices, info.undefined_commits
            ))),
            Ok(None) => findings.push(warn(
                "commit device cache schema missing or stale; run `rem rebuild`".to_string(),
            )),
            Err(err) => findings.push(warn(format!(
                "commit device cache is unreadable; run `rem rebuild`: {err}"
            ))),
        }
    } else {
        findings.push(warn("index missing; run `rem rebuild`".to_string()));
    }

    match transaction::validate_git_vault(workspace.root()) {
        Ok(info) => findings.push(ok(format!(
            "Git remote origin is supported for {}: {}",
            info.root.display(),
            info.origin_url
        ))),
        Err(err) => findings.push(warn(format!("Git vault validation failed: {err}"))),
    }

    check_gitignore(&mut findings, workspace.root());

    match transaction::pending_transactions(workspace) {
        Ok(pending) if pending.is_empty() => {
            findings.push(ok("no pending transaction journals".to_string()));
        }
        Ok(pending) => {
            for path in pending {
                if path
                    .file_name()
                    .is_some_and(|name| name == "active.lock" || name == "recovery.lock")
                {
                    findings.push(warn(format!(
                        "transaction lock present: {}; run `rem recover` for conservative stale-owner validation",
                        path.display()
                    )));
                } else {
                    findings.push(warn(format!(
                        "pending transaction journal: {}; run `rem recover` before any new mutation",
                        path.display()
                    )));
                }
            }
        }
        Err(err) => findings.push(warn(format!(
            "could not inspect transaction journals: {err}"
        ))),
    }

    match transaction::recovery_conflict_artifacts(workspace) {
        Ok(artifacts) if artifacts.is_empty() => {
            findings.push(ok("no recovery conflict artifacts".to_string()));
        }
        Ok(artifacts) => {
            for artifact in artifacts {
                findings.push(warn(format!(
                    "recovery conflict evidence requires manual resolution: {}",
                    artifact.display()
                )));
            }
        }
        Err(err) => findings.push(warn(format!(
            "recovery conflict evidence is unreadable or unsafe: {err}"
        ))),
    }

    match transaction::retained_quarantine_summary(workspace) {
        Ok(summary) if summary.entries == 0 => {
            findings.push(ok("no permanently retained quarantine evidence".to_string()));
        }
        Ok(summary) if summary.drifted_entries == 0 => findings.push(ok(format!(
            "permanently retained quarantine evidence: {} entr{} under {}; no automatic purge",
            summary.entries,
            if summary.entries == 1 { "y" } else { "ies" },
            workspace.retained_quarantines_dir().display()
        ))),
        Ok(summary) => findings.push(warn(format!(
            "permanently retained quarantine evidence changed after retention: {} of {} entries under {}; inspect only after all external writers stop; no automatic purge",
            summary.drifted_entries,
            summary.entries,
            workspace.retained_quarantines_dir().display()
        ))),
        Err(err) => findings.push(warn(format!(
            "retained quarantine evidence is unreadable or unsafe: {err}"
        ))),
    }

    Ok(findings)
}

fn search_index_info(workspace: &Workspace) -> Result<Option<search::SearchIndexInfo>> {
    let conn = rusqlite::Connection::open_with_flags(
        workspace.index_path(),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    search::inspect(&conn)
}

fn vector_index_info(workspace: &Workspace) -> Result<Option<vector::VectorIndexInfo>> {
    let conn = rusqlite::Connection::open(workspace.index_path())?;
    vector::inspect(&conn)
}

fn semantic_counts(workspace: &Workspace) -> Result<Option<(usize, usize, usize)>> {
    let conn = rusqlite::Connection::open(workspace.index_path())?;
    if !semantic::index_has_semantic_schema(&conn)? {
        return Ok(None);
    }
    Ok(Some(semantic::fact_counts(&conn)?))
}

fn conflict_count(workspace: &Workspace) -> Result<Option<usize>> {
    let conn = rusqlite::Connection::open(workspace.index_path())?;
    if !conflict::index_has_schema(&conn)? {
        return Ok(None);
    }
    Ok(Some(conflict::query(&conn, None, None)?.len()))
}

fn check_dir(findings: &mut Vec<DoctorFinding>, path: &Path, label: &str) {
    if path.is_dir() {
        findings.push(ok(format!("{label} exists: {}", path.display())));
    } else {
        findings.push(warn(format!("{label} missing: {}", path.display())));
    }
}

fn check_gitignore(findings: &mut Vec<DoctorFinding>, root: &Path) {
    let path = root.join(".gitignore");
    let raw = fs::read_to_string(&path).unwrap_or_default();
    if raw
        .lines()
        .any(|line| line.trim() == ".rem/cache/" || line.trim() == ".rem/cache")
    {
        findings.push(ok(".gitignore excludes .rem/cache/".to_string()));
    } else {
        findings.push(warn(
            "Git-backed vault should ignore .rem/cache/".to_string(),
        ));
    }

    if raw
        .lines()
        .any(|line| line.trim() == ".rem/tx/" || line.trim() == ".rem/tx")
    {
        findings.push(ok(".gitignore excludes .rem/tx/".to_string()));
    } else {
        findings.push(warn("Git-backed vault should ignore .rem/tx/".to_string()));
    }

    if raw.lines().any(|line| {
        line.trim() == ".rem/recovery-conflicts/" || line.trim() == ".rem/recovery-conflicts"
    }) {
        findings.push(ok(
            ".gitignore excludes .rem/recovery-conflicts/".to_string()
        ));
    } else {
        findings.push(warn(
            "Git-backed vault should ignore .rem/recovery-conflicts/".to_string(),
        ));
    }

    if raw.lines().any(|line| {
        line.trim() == ".rem/retained-quarantines/" || line.trim() == ".rem/retained-quarantines"
    }) {
        findings.push(ok(
            ".gitignore excludes .rem/retained-quarantines/".to_string()
        ));
    } else {
        findings.push(warn(
            "Git-backed vault should ignore .rem/retained-quarantines/".to_string(),
        ));
    }
}

fn ok(message: String) -> DoctorFinding {
    DoctorFinding {
        level: DoctorLevel::Ok,
        message,
    }
}

fn warn(message: String) -> DoctorFinding {
    DoctorFinding {
        level: DoctorLevel::Warn,
        message,
    }
}
