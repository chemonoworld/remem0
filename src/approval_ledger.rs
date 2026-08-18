use std::collections::BTreeMap;

use color_eyre::eyre::{Result, WrapErr, eyre};

use crate::{
    approval::{self, ReachableTrustState, ValidatedTrust},
    conflict_batch, git_command,
    workspace::Workspace,
};

const MAX_GIT_APPROVAL_RECORD_BYTES: usize = 1024 * 1024;

/// Loads the current approval trust and validates every boundary that makes it
/// authoritative: the append-only reachable anchor chain, exact conflict-ledger
/// proof links, and the signed legacy-v2 allowlist.
pub fn load_validated(workspace: &Workspace) -> Result<Option<ValidatedTrust>> {
    let current = approval::load_and_validate(workspace.root())?;
    let reachable = reachable_trust_states(workspace)?;
    let proof_links = conflict_batch::expected_approval_links(workspace)?;
    let applied_v2 = conflict_batch::applied_v2_batch_ids(workspace)?;

    match current {
        Some(trust) => {
            approval::validate_reachable_stickiness(&trust, &reachable)?;
            approval::validate_conflict_ledger_links(&trust, &proof_links, &applied_v2)?;
            Ok(Some(trust))
        }
        None => {
            if !reachable.is_empty() {
                return Err(eyre!(
                    "current approval trust was removed even though an enrolled trust anchor remains reachable from Git refs"
                ));
            }
            if !proof_links.is_empty() {
                return Err(eyre!(
                    "conflict ledger references cryptographic approvals before a trust anchor is enrolled"
                ));
            }
            Ok(None)
        }
    }
}

pub fn require_validated(workspace: &Workspace) -> Result<ValidatedTrust> {
    load_validated(workspace)?.ok_or_else(|| {
        eyre!(
            "no human-approval trust anchor is enrolled; run `rem approval enroll` in a trusted manual ceremony"
        )
    })
}

fn reachable_trust_states(workspace: &Workspace) -> Result<Vec<ReachableTrustState>> {
    let output = git_command::in_repository(workspace.root())
        .args(["rev-list", "--all"])
        .output()
        .wrap_err("failed to enumerate reachable Git revisions for approval trust")?;
    if !output.status.success() {
        return Err(eyre!(
            "failed to enumerate reachable Git revisions for approval trust: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let revisions =
        std::str::from_utf8(&output.stdout).wrap_err("Git returned non-UTF-8 revision ids")?;
    let mut states = Vec::new();
    for revision in revisions.lines().filter(|line| !line.is_empty()) {
        if !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(eyre!("Git returned an invalid revision id {revision:?}"));
        }
        if let Some(state) = trust_state_at_revision(workspace, revision)? {
            states.push(state);
        }
    }
    Ok(states)
}

fn trust_state_at_revision(
    workspace: &Workspace,
    revision: &str,
) -> Result<Option<ReachableTrustState>> {
    let output = git_command::in_repository(workspace.root())
        .args([
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            revision,
            "--",
            "approvals",
        ])
        .output()
        .wrap_err_with(|| format!("failed to inspect approval trust at {revision}"))?;
    if !output.status.success() {
        return Err(eyre!(
            "failed to inspect approval trust at {revision}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let mut vault = None;
    let mut anchors = BTreeMap::new();
    let mut proofs = BTreeMap::new();
    for raw_entry in output.stdout.split(|byte| *byte == 0) {
        if raw_entry.is_empty() {
            continue;
        }
        let separator = raw_entry
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| eyre!("malformed Git tree entry at {revision}"))?;
        let (header, path_with_separator) = raw_entry.split_at(separator);
        let path = &path_with_separator[1..];
        let header = std::str::from_utf8(header)
            .wrap_err_with(|| format!("non-UTF-8 Git tree header at {revision}"))?;
        let mut fields = header.split_ascii_whitespace();
        let mode = fields.next().unwrap_or_default();
        let object_type = fields.next().unwrap_or_default();
        let object_id = fields.next().unwrap_or_default();
        if fields.next().is_some()
            || mode != "100644"
            || object_type != "blob"
            || !object_id.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(eyre!(
                "approval trust at {revision} contains a non-regular or malformed tracked entry"
            ));
        }
        let path = std::str::from_utf8(path)
            .wrap_err_with(|| format!("approval trust at {revision} has a non-UTF-8 path"))?;
        let bytes = read_bounded_git_blob(workspace, revision, object_id)?;
        match approval_record_slot(path)? {
            ApprovalRecordSlot::Vault => {
                if vault.replace(bytes).is_some() {
                    return Err(eyre!("duplicate approvals/vault.toml at {revision}"));
                }
            }
            ApprovalRecordSlot::Anchor(id) => {
                if anchors.insert(id, bytes).is_some() {
                    return Err(eyre!("duplicate approval anchor at {revision}"));
                }
            }
            ApprovalRecordSlot::Proof(id) => {
                if proofs.insert(id, bytes).is_some() {
                    return Err(eyre!("duplicate approval proof at {revision}"));
                }
            }
        }
    }

    let Some(vault) = vault else {
        if anchors.is_empty() && proofs.is_empty() {
            return Ok(None);
        }
        return Err(eyre!(
            "reachable revision {revision} contains approval artifacts without approvals/vault.toml"
        ));
    };
    let trust = approval::validate_record_set(&vault, &anchors, &proofs)
        .wrap_err_with(|| format!("invalid reachable approval trust at {revision}"))?;
    Ok(Some(ReachableTrustState::from_validated(revision, &trust)))
}

enum ApprovalRecordSlot {
    Vault,
    Anchor(String),
    Proof(String),
}

fn approval_record_slot(path: &str) -> Result<ApprovalRecordSlot> {
    if path == "approvals/vault.toml" {
        return Ok(ApprovalRecordSlot::Vault);
    }
    for (directory, constructor) in [
        (
            "approvals/anchors/",
            ApprovalRecordSlot::Anchor as fn(String) -> ApprovalRecordSlot,
        ),
        ("approvals/proofs/", ApprovalRecordSlot::Proof),
    ] {
        if let Some(name) = path.strip_prefix(directory)
            && let Some(id) = name.strip_suffix(".toml")
            && !id.is_empty()
            && !id.contains('/')
        {
            return Ok(constructor(id.to_string()));
        }
    }
    Err(eyre!(
        "reachable approval trust contains unsupported tracked path {path:?}"
    ))
}

fn read_bounded_git_blob(
    workspace: &Workspace,
    revision: &str,
    object_id: &str,
) -> Result<Vec<u8>> {
    let size = git_command::in_repository(workspace.root())
        .args(["cat-file", "-s", object_id])
        .output()
        .wrap_err_with(|| format!("failed to size approval record at {revision}"))?;
    if !size.status.success() {
        return Err(eyre!(
            "failed to size approval record at {revision}: {}",
            String::from_utf8_lossy(&size.stderr).trim()
        ));
    }
    let size: usize = std::str::from_utf8(&size.stdout)
        .wrap_err("Git returned a non-UTF-8 blob size")?
        .trim()
        .parse()
        .wrap_err("Git returned an invalid blob size")?;
    if size > MAX_GIT_APPROVAL_RECORD_BYTES {
        return Err(eyre!(
            "approval record at {revision} exceeds the {} byte limit",
            MAX_GIT_APPROVAL_RECORD_BYTES
        ));
    }
    let blob = git_command::in_repository(workspace.root())
        .args(["cat-file", "blob", object_id])
        .output()
        .wrap_err_with(|| format!("failed to read approval record at {revision}"))?;
    if !blob.status.success() || blob.stdout.len() != size {
        return Err(eyre!(
            "failed to read exact approval record bytes at {revision}"
        ));
    }
    Ok(blob.stdout)
}
