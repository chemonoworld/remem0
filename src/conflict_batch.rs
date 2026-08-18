use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs, io,
    path::{Path, PathBuf},
    str::FromStr,
};

use color_eyre::eyre::{Result, WrapErr, eyre};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::{
    approval::{LedgerProofLink, ProofKind},
    conflict::{Conflict, ConflictKind, ConflictStatus, DecisionDiagnostic},
    frontmatter::{self, FieldValue},
    git_command,
    memory::{self, Memory},
    semantic::{self, SemanticExtraction, SemanticFact},
    transaction,
    workspace::{self, Workspace},
};

pub const LEGACY_LEDGER_VERSION: u32 = 2;
pub const CURRENT_LEDGER_VERSION: u32 = 3;
const MAX_RECOMMENDATION_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ConflictDecision {
    KeepBoth,
    KeepMemory,
    KeepFact,
    MarkHistorical,
}

impl ConflictDecision {
    pub fn label(self) -> &'static str {
        match self {
            Self::KeepBoth => "keep-both",
            Self::KeepMemory => "keep-memory",
            Self::KeepFact => "keep-fact",
            Self::MarkHistorical => "mark-historical",
        }
    }
}

impl fmt::Display for ConflictDecision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

impl FromStr for ConflictDecision {
    type Err = color_eyre::Report;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "keep-both" => Ok(Self::KeepBoth),
            "keep-memory" => Ok(Self::KeepMemory),
            "keep-fact" => Ok(Self::KeepFact),
            "mark-historical" => Ok(Self::MarkHistorical),
            other => Err(eyre!("unknown conflict decision {other:?}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Risk {
    Normal,
    Uncertain,
    Critical,
}

impl Risk {
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Uncertain => "uncertain",
            Self::Critical => "critical",
        }
    }

    pub fn priority(self) -> u8 {
        match self {
            Self::Critical => 0,
            Self::Uncertain => 1,
            Self::Normal => 2,
        }
    }
}

impl FromStr for Risk {
    type Err = color_eyre::Report;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "normal" => Ok(Self::Normal),
            "uncertain" => Ok(Self::Uncertain),
            "critical" => Ok(Self::Critical),
            other => Err(eyre!("unknown conflict risk {other:?}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BatchState {
    Draft,
    Applied,
}

impl BatchState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Applied => "applied",
        }
    }
}

impl FromStr for BatchState {
    type Err = color_eyre::Report;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "draft" => Ok(Self::Draft),
            "applied" => Ok(Self::Applied),
            other => Err(eyre!("unknown conflict batch state {other:?}")),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConflictBatch {
    pub ledger_version: u32,
    pub id: String,
    pub state: BatchState,
    pub created_at: String,
    pub conflict_ids: Vec<String>,
    pub approved_digest: Option<String>,
    pub final_approved_by: Option<String>,
    pub final_approval_id: Option<String>,
    pub final_approval_subject_digest: Option<String>,
    pub applied_at: Option<String>,
}

impl ConflictBatch {
    pub fn approval_status(&self) -> ApprovalAnchorStatus {
        if self.ledger_version == LEGACY_LEDGER_VERSION {
            ApprovalAnchorStatus::LegacyUnanchored
        } else if self.final_approval_id.is_some() {
            ApprovalAnchorStatus::Anchored
        } else {
            ApprovalAnchorStatus::Unanchored
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConflictBatchItem {
    pub ledger_version: u32,
    pub batch_id: String,
    pub conflict_id: String,
    pub evidence_hash: String,
    pub kind: ConflictKind,
    pub risk: Risk,
    pub recommended_risk: Option<Risk>,
    pub memory_ids: Vec<String>,
    pub fact_ids: Vec<String>,
    pub body_refs: Vec<String>,
    pub provenance_refs: Vec<String>,
    pub fact_refs: Vec<String>,
    pub recommended_decision: Option<ConflictDecision>,
    pub recommended_keep: Option<String>,
    pub recommended_at: Option<String>,
    pub recommendation_reason: Option<String>,
    pub recommended_by: Option<String>,
    pub recommendation_at: Option<String>,
    pub recommendation_revision: u64,
    pub decision: Option<ConflictDecision>,
    pub keep: Option<String>,
    pub effective_at: Option<String>,
    pub human_reason: Option<String>,
    pub human_decided_by: Option<String>,
    pub human_approval_id: Option<String>,
    pub human_approval_action: Option<String>,
    pub human_approval_subject_digest: Option<String>,
    pub human_decided_at: Option<String>,
    pub human_revision: u64,
}

impl ConflictBatchItem {
    pub fn review_risk(&self) -> Risk {
        match (self.risk, self.recommended_risk) {
            (Risk::Critical, _) | (_, Some(Risk::Critical)) => Risk::Critical,
            (Risk::Uncertain, _) | (_, Some(Risk::Uncertain)) => Risk::Uncertain,
            _ => Risk::Normal,
        }
    }

    pub fn approval_status(&self) -> ApprovalAnchorStatus {
        if self.ledger_version == LEGACY_LEDGER_VERSION {
            ApprovalAnchorStatus::LegacyUnanchored
        } else if self.human_approval_id.is_some() {
            ApprovalAnchorStatus::Anchored
        } else {
            ApprovalAnchorStatus::Unanchored
        }
    }
}

#[derive(Clone, Debug)]
pub struct PlannedItem {
    pub item: ConflictBatchItem,
    pub conflict: Conflict,
}

#[derive(Clone, Debug)]
pub struct BatchPlan {
    pub batch: ConflictBatch,
    pub digest: String,
    pub items: Vec<PlannedItem>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ItemState {
    Unreviewed,
    HumanDecided,
    Stale,
    Applied,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApprovalAnchorStatus {
    Anchored,
    Unanchored,
    LegacyUnanchored,
}

impl ApprovalAnchorStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Anchored => "anchored",
            Self::Unanchored => "unanchored",
            Self::LegacyUnanchored => "legacy-unanchored",
        }
    }
}

impl ItemState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unreviewed => "unreviewed",
            Self::HumanDecided => "human-decided",
            Self::Stale => "stale",
            Self::Applied => "applied",
        }
    }
}

#[derive(Clone, Debug)]
pub struct BatchItemStatus {
    pub conflict_id: String,
    pub evidence_hash: String,
    pub state: ItemState,
    pub decision: Option<ConflictDecision>,
    pub risk: Risk,
    pub approval_status: ApprovalAnchorStatus,
    pub approval_id: Option<String>,
    pub approval_action: Option<String>,
    pub approval_subject_digest: Option<String>,
}

#[derive(Clone, Debug)]
pub struct BatchStatus {
    pub batch: ConflictBatch,
    pub items: Vec<BatchItemStatus>,
    pub ready: bool,
    pub digest: Option<String>,
    pub approval_status: ApprovalAnchorStatus,
    pub approval_id: Option<String>,
    pub approval_action: Option<String>,
    pub approval_subject_digest: Option<String>,
}

#[derive(Clone, Debug)]
pub struct HumanDecisionInput {
    pub conflict_id: String,
    pub expected_recommendation_revision: u64,
    pub expected_human_revision: u64,
    pub decision: ConflictDecision,
    pub keep: Option<String>,
    pub effective_at: Option<i64>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug)]
pub struct HistorySummary {
    pub path: String,
    pub event: String,
    pub conflict_id: String,
    pub batch_id: Option<String>,
    pub evidence_hash: Option<String>,
    pub decision: Option<String>,
    pub keep: Option<String>,
    pub effective_at: Option<String>,
    pub actor: Option<String>,
    pub reason: Option<String>,
    pub occurred_at: Option<String>,
    pub recommendation_revision: Option<u64>,
    pub human_revision: Option<u64>,
    pub ledger_version: Option<u32>,
    pub approval_status: ApprovalAnchorStatus,
    pub approval_id: Option<String>,
    pub approval_action: Option<String>,
    pub approval_subject_digest: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum LedgerApprovalPurpose {
    HumanDecision,
    BatchApply,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct LedgerApprovalReference {
    pub approval_id: String,
    pub purpose: LedgerApprovalPurpose,
    pub batch_id: String,
    pub approval_action: String,
    pub approval_subject_digest: [u8; 32],
    pub issued_at: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecommendationManifest {
    version: u32,
    batch_id: String,
    recommended_by: String,
    recommendations: Vec<RecommendationInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecommendationInput {
    conflict_id: String,
    evidence_hash: String,
    decision: String,
    keep: Option<String>,
    at: Option<String>,
    reason: Option<String>,
    risk: Option<String>,
}

#[derive(Clone, Debug)]
struct HistoryEvent {
    ledger_version: u32,
    event: String,
    batch_id: String,
    conflict_id: String,
    evidence_hash: String,
    risk: Risk,
    recommended_risk: Option<Risk>,
    memory_ids: Vec<String>,
    body_refs: Vec<String>,
    provenance_refs: Vec<String>,
    fact_refs: Vec<String>,
    decision: Option<String>,
    keep: Option<String>,
    effective_at: Option<String>,
    actor: Option<String>,
    approval_id: Option<String>,
    approval_action: Option<String>,
    approval_subject_digest: Option<String>,
    reason: Option<String>,
    occurred_at: String,
    review_digest: Option<String>,
    recommendation_revision: Option<u64>,
    human_revision: Option<u64>,
}

#[derive(Default)]
struct ReferenceExpectations {
    memory_ids: BTreeSet<String>,
    body_hashes: BTreeMap<String, BTreeSet<String>>,
    provenance_hashes: BTreeMap<String, String>,
    fact_hashes: BTreeMap<String, String>,
    applied_batch_ids: Vec<String>,
    unbound_legacy_records: usize,
    approval_references: Vec<LedgerApprovalReference>,
    applied_v2_batch_ids: Vec<String>,
}

#[derive(Clone, Debug)]
struct StructuredHistory {
    ledger_version: u32,
    event: String,
    batch_id: String,
    conflict_id: String,
    evidence_hash: String,
    risk: Risk,
    recommended_risk: Option<Risk>,
    memory_ids: Vec<String>,
    body_refs: Vec<String>,
    provenance_refs: Vec<String>,
    fact_refs: Vec<String>,
    decision: Option<ConflictDecision>,
    keep: Option<String>,
    effective_at: Option<String>,
    actor: Option<String>,
    approval_id: Option<String>,
    approval_action: Option<String>,
    approval_subject_digest: Option<String>,
    reason: Option<String>,
    occurred_at: String,
    review_digest: Option<String>,
    recommendation_revision: Option<u64>,
    human_revision: Option<u64>,
}

pub fn create_batch(
    workspace: &Workspace,
    conflicts: &[Conflict],
) -> Result<(ConflictBatch, bool)> {
    create_batch_from(workspace, workspace, conflicts)
}

pub fn preview_v3_batch_id(conflicts: &[Conflict]) -> Result<String> {
    if conflicts.is_empty() {
        return Err(eyre!("no open semantic conflicts to put in a batch"));
    }
    let mut conflicts = conflicts.iter().collect::<Vec<_>>();
    conflicts.sort_by(|left, right| left.id.cmp(&right.id));
    let mut seen = BTreeSet::new();
    for conflict in &conflicts {
        validate_id(&conflict.id, "conflict")?;
        validate_id(&conflict.evidence_hash, "evidence")?;
        if !seen.insert(conflict.id.as_str()) {
            return Err(eyre!(
                "conflict {} occurs more than once in the proposed batch",
                conflict.id
            ));
        }
    }
    let canonical = conflicts
        .iter()
        .map(|conflict| format!("{}:{}", conflict.id, conflict.evidence_hash))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(semantic::strong_id(
        "batch",
        &format!("version:{CURRENT_LEDGER_VERSION}\n{canonical}"),
    ))
}

pub fn preview_batch(
    workspace: &Workspace,
    conflicts: &[Conflict],
) -> Result<(ConflictBatch, Vec<ConflictBatchItem>)> {
    let id = preview_v3_batch_id(conflicts)?;
    let mut items = conflicts
        .iter()
        .map(|conflict| capture_item(workspace, &id, conflict))
        .collect::<Result<Vec<_>>>()?;
    validate_no_overlapping_items(&items)?;
    items.sort_by(|left, right| {
        left.review_risk()
            .priority()
            .cmp(&right.review_risk().priority())
            .then_with(|| left.conflict_id.cmp(&right.conflict_id))
    });
    let batch = ConflictBatch {
        ledger_version: CURRENT_LEDGER_VERSION,
        id,
        state: BatchState::Draft,
        created_at: semantic::now_unix_seconds().to_string(),
        conflict_ids: items.iter().map(|item| item.conflict_id.clone()).collect(),
        approved_digest: None,
        final_approved_by: None,
        final_approval_id: None,
        final_approval_subject_digest: None,
        applied_at: None,
    };
    Ok((batch, items))
}

pub fn load_existing_batch_for_conflicts(
    workspace: &Workspace,
    conflicts: &[Conflict],
) -> Result<Option<(ConflictBatch, Vec<ConflictBatchItem>)>> {
    let id = preview_v3_batch_id(conflicts)?;
    let path = batch_manifest_path(workspace, &id)?;
    let exists = match transaction::transaction_path_entry(&path)? {
        transaction::TransactionPathEntry::Live => path.exists(),
        transaction::TransactionPathEntry::Regular { .. } => true,
        transaction::TransactionPathEntry::Absent => false,
        transaction::TransactionPathEntry::Symlink { .. }
        | transaction::TransactionPathEntry::Directory => {
            return Err(eyre!(
                "conflict batch path {} must be a regular file",
                path.display()
            ));
        }
    };
    if !exists {
        return Ok(None);
    }
    let batch = load_batch(workspace, &id)?;
    let items = load_batch_items(workspace, &batch)?;
    let expected = conflicts
        .iter()
        .map(|conflict| (conflict.id.as_str(), conflict.evidence_hash.as_str()))
        .collect::<BTreeMap<_, _>>();
    let actual = items
        .iter()
        .map(|item| (item.conflict_id.as_str(), item.evidence_hash.as_str()))
        .collect::<BTreeMap<_, _>>();
    if actual != expected {
        return Err(eyre!(
            "conflict batch {} has an inconsistent stored evidence snapshot",
            id
        ));
    }
    Ok(Some((batch, items)))
}

pub fn create_batch_from(
    read_workspace: &Workspace,
    write_workspace: &Workspace,
    conflicts: &[Conflict],
) -> Result<(ConflictBatch, bool)> {
    if conflicts.is_empty() {
        return Err(eyre!("no open semantic conflicts to put in a batch"));
    }
    let mut conflicts = conflicts.to_vec();
    conflicts.sort_by(|left, right| left.id.cmp(&right.id));
    let canonical = conflicts
        .iter()
        .map(|conflict| format!("{}:{}", conflict.id, conflict.evidence_hash))
        .collect::<Vec<_>>()
        .join("\n");
    let id = preview_v3_batch_id(&conflicts)?;
    let mut items = conflicts
        .iter()
        .map(|conflict| capture_item(read_workspace, &id, conflict))
        .collect::<Result<Vec<_>>>()?;
    validate_no_overlapping_items(&items)?;
    items.sort_by(|left, right| {
        left.review_risk()
            .priority()
            .cmp(&right.review_risk().priority())
            .then_with(|| left.conflict_id.cmp(&right.conflict_id))
    });
    let batch = ConflictBatch {
        ledger_version: CURRENT_LEDGER_VERSION,
        id: id.clone(),
        state: BatchState::Draft,
        created_at: semantic::now_unix_seconds().to_string(),
        conflict_ids: items.iter().map(|item| item.conflict_id.clone()).collect(),
        approved_digest: None,
        final_approved_by: None,
        final_approval_id: None,
        final_approval_subject_digest: None,
        applied_at: None,
    };

    let read_manifest_path = batch_manifest_path(read_workspace, &id)?;
    let manifest_exists = match transaction::transaction_path_entry(&read_manifest_path)? {
        transaction::TransactionPathEntry::Live => read_manifest_path.exists(),
        transaction::TransactionPathEntry::Regular { .. } => true,
        transaction::TransactionPathEntry::Absent => false,
        transaction::TransactionPathEntry::Symlink { .. }
        | transaction::TransactionPathEntry::Directory => {
            return Err(eyre!(
                "conflict batch path {} must be a regular file",
                read_manifest_path.display()
            ));
        }
    };
    if manifest_exists {
        let existing = load_batch(read_workspace, &id)?;
        if existing.conflict_ids == batch.conflict_ids {
            let items = load_batch_items(read_workspace, &existing)?;
            let mut evidence = items
                .iter()
                .map(|item| format!("{}:{}", item.conflict_id, item.evidence_hash))
                .collect::<Vec<_>>();
            evidence.sort();
            let evidence = evidence.join("\n");
            if evidence != canonical {
                return Err(eyre!(
                    "conflict batch {} has an inconsistent stored evidence snapshot",
                    id
                ));
            }
            return Ok((existing, false));
        }
        return Err(eyre!(
            "conflict batch {} already exists with different content",
            id
        ));
    }

    ensure_batch_layout(write_workspace, &id)?;
    let manifest_path = batch_manifest_path(write_workspace, &id)?;
    write_new_regular(&manifest_path, &render_batch(&batch), "conflict batch")?;
    for item in &items {
        let path = batch_item_path(write_workspace, &id, &item.conflict_id)?;
        write_new_regular(&path, &render_item(item), "conflict batch item")?;
        let mut event = HistoryEvent::from_item("created", item, Some("rem"), None);
        event.occurred_at = batch.created_at.clone();
        write_history_event(write_workspace, &event)?;
    }
    Ok((batch, true))
}

pub fn load_batch(workspace: &Workspace, batch_id: &str) -> Result<ConflictBatch> {
    let path = batch_manifest_path(workspace, batch_id)?;
    let raw = read_regular(&path, "conflict batch")?;
    parse_batch(&path, &raw)
}

pub fn load_batch_items(
    workspace: &Workspace,
    batch: &ConflictBatch,
) -> Result<Vec<ConflictBatchItem>> {
    let mut items = Vec::new();
    for conflict_id in &batch.conflict_ids {
        let path = batch_item_path(workspace, &batch.id, conflict_id)?;
        let raw = read_regular(&path, "conflict batch item")?;
        let item = parse_item(&path, &raw)?;
        if item.batch_id != batch.id || item.conflict_id != *conflict_id {
            return Err(eyre!(
                "conflict batch item {} does not match its batch manifest",
                path.display()
            ));
        }
        items.push(item);
    }
    validate_no_overlapping_items(&items)?;
    Ok(items)
}

pub fn import_recommendations(
    workspace: &Workspace,
    batch_id: &str,
    manifest_path: &Path,
) -> Result<usize> {
    let batch = load_batch(workspace, batch_id)?;
    ensure_draft(&batch)?;
    let mut items = load_batch_items(workspace, &batch)?;
    let manifest = parse_recommendation_manifest(manifest_path)?;
    if manifest.version != 1 {
        return Err(eyre!(
            "unsupported recommendation manifest version {}; expected 1",
            manifest.version
        ));
    }
    if manifest.batch_id != batch.id {
        return Err(eyre!(
            "recommendation manifest batch_id {} does not match {}",
            manifest.batch_id,
            batch.id
        ));
    }
    validate_actor(&manifest.recommended_by, "recommended_by")?;

    let mut by_id = BTreeMap::new();
    for recommendation in manifest.recommendations {
        let conflict_id = recommendation.conflict_id.clone();
        if by_id.insert(conflict_id.clone(), recommendation).is_some() {
            return Err(eyre!("duplicate recommendation for conflict {conflict_id}"));
        }
    }
    for conflict_id in by_id.keys() {
        if !batch.conflict_ids.contains(conflict_id) {
            return Err(eyre!(
                "recommendation references conflict {conflict_id} outside batch {}",
                batch.id
            ));
        }
    }

    let recommendation_at = semantic::now_unix_seconds().to_string();
    let mut changed = Vec::new();
    for item in &mut items {
        let Some(recommendation) = by_id.remove(&item.conflict_id) else {
            continue;
        };
        if item.decision.is_some() {
            return Err(eyre!(
                "conflict {} already has a human decision; recommendations are frozen after review",
                item.conflict_id
            ));
        }
        if recommendation.evidence_hash != item.evidence_hash {
            return Err(eyre!(
                "recommendation evidence for conflict {} is stale: expected {}, got {}",
                item.conflict_id,
                item.evidence_hash,
                recommendation.evidence_hash
            ));
        }
        let decision = ConflictDecision::from_str(&recommendation.decision)?;
        let effective_at = recommendation
            .at
            .as_deref()
            .map(semantic::parse_time_to_unix_seconds)
            .transpose()?;
        let (keep, effective_at) =
            validate_choice(item, decision, recommendation.keep.as_deref(), effective_at)?;
        validate_optional_reason(recommendation.reason.as_deref(), "recommendation reason")?;
        let recommended_risk = recommendation
            .risk
            .as_deref()
            .map(Risk::from_str)
            .transpose()?;
        if item.risk == Risk::Critical
            && recommended_risk.is_some_and(|risk| risk != Risk::Critical)
        {
            return Err(eyre!(
                "recommendation cannot de-escalate critical conflict {}",
                item.conflict_id
            ));
        }
        let recommended_at = effective_at.map(|value| value.to_string());
        let unchanged = item.recommended_risk == recommended_risk
            && item.recommended_decision == Some(decision)
            && item.recommended_keep == keep
            && item.recommended_at == recommended_at
            && item.recommendation_reason == recommendation.reason
            && item.recommended_by.as_deref() == Some(manifest.recommended_by.as_str());
        if unchanged {
            continue;
        }
        item.recommended_risk = recommended_risk;
        item.recommended_decision = Some(decision);
        item.recommended_keep = keep;
        item.recommended_at = recommended_at;
        item.recommendation_reason = recommendation.reason;
        item.recommended_by = Some(manifest.recommended_by.clone());
        item.recommendation_at = Some(recommendation_at.clone());
        item.recommendation_revision = item
            .recommendation_revision
            .checked_add(1)
            .ok_or_else(|| eyre!("recommendation revision overflow"))?;
        changed.push(item.clone());
    }
    if !by_id.is_empty() {
        return Err(eyre!("recommendation manifest contains unknown conflicts"));
    }

    for item in &changed {
        write_existing_regular(
            &batch_item_path(workspace, &batch.id, &item.conflict_id)?,
            &render_item(item),
            "conflict batch item",
        )?;
        let mut event = HistoryEvent::from_item(
            "recommended",
            item,
            item.recommended_by.as_deref(),
            item.recommendation_reason.as_deref(),
        );
        // Existing v2 records remain byte-for-byte immutable, but every history
        // record created by this implementation uses the current schema.
        event.ledger_version = CURRENT_LEDGER_VERSION;
        event.occurred_at = item
            .recommendation_at
            .clone()
            .ok_or_else(|| eyre!("recommendation timestamp is missing"))?;
        write_history_event(workspace, &event)?;
    }
    Ok(changed.len())
}

#[allow(clippy::too_many_arguments)]
pub fn save_human_decisions_anchored(
    workspace: &Workspace,
    batch_id: &str,
    reviewer: &str,
    decisions: &[HumanDecisionInput],
    approval_id: &str,
    approval_action: &str,
    approval_subject_digest: [u8; 32],
    decided_at: i64,
) -> Result<usize> {
    validate_actor(reviewer, "reviewer")?;
    validate_approval_id(approval_id)?;
    if decided_at < 0 {
        return Err(eyre!(
            "approval decided_at must be non-negative Unix seconds"
        ));
    }
    let mut batch = load_batch(workspace, batch_id)?;
    ensure_draft(&batch)?;
    let mut items = load_batch_items(workspace, &batch)?;
    let expected_subject =
        review_approval_subject_digest(&batch, &items, decisions, approval_action, reviewer)?;
    if expected_subject != approval_subject_digest {
        return Err(eyre!(
            "conflict review approval subject does not match the locked batch state"
        ));
    }
    let approval_subject_digest = hex_digest(&approval_subject_digest);
    let mut by_id = BTreeMap::new();
    for decision in decisions {
        if by_id
            .insert(decision.conflict_id.clone(), decision.clone())
            .is_some()
        {
            return Err(eyre!(
                "duplicate human decision for conflict {}",
                decision.conflict_id
            ));
        }
    }
    for conflict_id in by_id.keys() {
        if !batch.conflict_ids.contains(conflict_id) {
            return Err(eyre!(
                "human decision references conflict {conflict_id} outside batch {}",
                batch.id
            ));
        }
    }

    let decided_at = decided_at.to_string();
    let mut changed = Vec::new();
    for item in &mut items {
        let Some(decision) = by_id.remove(&item.conflict_id) else {
            continue;
        };
        if item.recommendation_revision != decision.expected_recommendation_revision {
            return Err(eyre!(
                "recommendation for conflict {} changed concurrently (expected revision {}, current revision {}); rerun review",
                item.conflict_id,
                decision.expected_recommendation_revision,
                item.recommendation_revision
            ));
        }
        if item.human_revision != decision.expected_human_revision {
            return Err(eyre!(
                "human decision for conflict {} changed concurrently (expected revision {}, current revision {}); rerun review",
                item.conflict_id,
                decision.expected_human_revision,
                item.human_revision
            ));
        }
        validate_optional_reason(decision.reason.as_deref(), "human reason")?;
        let (keep, effective_at) = validate_choice(
            item,
            decision.decision,
            decision.keep.as_deref(),
            decision.effective_at,
        )?;
        let effective_at = effective_at.map(|value| value.to_string());
        if item.decision.is_some() {
            let unchanged = item.decision == Some(decision.decision)
                && item.keep == keep
                && item.effective_at == effective_at
                && item.human_reason == decision.reason
                && item.human_approval_id.as_deref() == Some(approval_id)
                && item.human_approval_action.as_deref() == Some(approval_action)
                && item.human_approval_subject_digest.as_deref()
                    == Some(approval_subject_digest.as_str())
                && item.human_decided_at.as_deref() == Some(decided_at.as_str());
            if unchanged {
                continue;
            }
        }
        item.ledger_version = CURRENT_LEDGER_VERSION;
        item.decision = Some(decision.decision);
        item.keep = keep;
        item.effective_at = effective_at;
        item.human_reason = decision.reason;
        item.human_decided_by = Some(reviewer.to_string());
        item.human_approval_id = Some(approval_id.to_string());
        item.human_approval_action = Some(approval_action.to_string());
        item.human_approval_subject_digest = Some(approval_subject_digest.clone());
        item.human_decided_at = Some(decided_at.clone());
        item.human_revision = item
            .human_revision
            .checked_add(1)
            .ok_or_else(|| eyre!("human decision revision overflow"))?;
        changed.push(item.clone());
    }
    if !by_id.is_empty() {
        return Err(eyre!("human decisions contain unknown conflicts"));
    }

    if changed.is_empty() {
        return Ok(0);
    }
    ensure_approval_id_unused(workspace, approval_id)?;

    if batch.ledger_version == LEGACY_LEDGER_VERSION {
        batch.ledger_version = CURRENT_LEDGER_VERSION;
        batch.final_approval_id = None;
        batch.final_approval_subject_digest = None;
        write_existing_regular(
            &batch_manifest_path(workspace, &batch.id)?,
            &render_batch(&batch),
            "conflict batch",
        )?;
    }

    for item in &changed {
        write_existing_regular(
            &batch_item_path(workspace, &batch.id, &item.conflict_id)?,
            &render_item(item),
            "conflict batch item",
        )?;
        let mut event = HistoryEvent::from_item(
            "human-decided",
            item,
            item.human_decided_by.as_deref(),
            item.human_reason.as_deref(),
        );
        event.occurred_at = item
            .human_decided_at
            .clone()
            .ok_or_else(|| eyre!("human decision timestamp is missing"))?;
        write_history_event(workspace, &event)?;
    }
    Ok(changed.len())
}

pub fn plan_batch(
    workspace: &Workspace,
    batch_id: &str,
    current_conflicts: &[Conflict],
) -> Result<BatchPlan> {
    let batch = load_batch(workspace, batch_id)?;
    ensure_draft(&batch)?;
    if batch.ledger_version != CURRENT_LEDGER_VERSION {
        return Err(eyre!(
            "conflict batch {} is a legacy-unanchored draft; re-attest every decision with durable approvals before planning",
            batch.id
        ));
    }
    let items = load_batch_items(workspace, &batch)?;
    let current = current_conflicts
        .iter()
        .map(|conflict| (conflict.id.clone(), conflict))
        .collect::<BTreeMap<_, _>>();

    validate_no_new_overlaps(&items, current_conflicts)?;
    let mut planned = Vec::new();
    for item in items {
        let conflict = current.get(&item.conflict_id).ok_or_else(|| {
            eyre!(
                "conflict {} is no longer present; batch {} is stale",
                item.conflict_id,
                batch.id
            )
        })?;
        if conflict.evidence_hash != item.evidence_hash {
            return Err(eyre!(
                "conflict {} evidence changed from {} to {}; batch {} is stale",
                item.conflict_id,
                item.evidence_hash,
                conflict.evidence_hash,
                batch.id
            ));
        }
        let decision = item.decision.ok_or_else(|| {
            eyre!(
                "conflict {} has no human decision; batch {} is not ready",
                item.conflict_id,
                batch.id
            )
        })?;
        if item.ledger_version != CURRENT_LEDGER_VERSION || item.human_approval_id.is_none() {
            return Err(eyre!(
                "conflict {} has no anchored human decision; batch {} is not ready",
                item.conflict_id,
                batch.id
            ));
        }
        if item.human_approval_action.is_none() || item.human_approval_subject_digest.is_none() {
            return Err(eyre!(
                "conflict {} has incomplete approval binding metadata",
                item.conflict_id
            ));
        }
        if item.human_decided_by.is_none() || item.human_decided_at.is_none() {
            return Err(eyre!(
                "conflict {} has incomplete human review metadata",
                item.conflict_id
            ));
        }
        let effective_at = item.effective_at.as_deref().map(parse_i64).transpose()?;
        validate_choice(&item, decision, item.keep.as_deref(), effective_at)?;
        planned.push(PlannedItem {
            item,
            conflict: (*conflict).clone(),
        });
    }
    planned.sort_by(|left, right| left.item.conflict_id.cmp(&right.item.conflict_id));
    let digest = review_digest(&batch, &planned);
    Ok(BatchPlan {
        batch,
        digest,
        items: planned,
    })
}

pub fn inspect_batch(
    workspace: &Workspace,
    batch_id: &str,
    current_conflicts: &[Conflict],
) -> Result<BatchStatus> {
    let batch = load_batch(workspace, batch_id)?;
    let items = load_batch_items(workspace, &batch)?;
    if batch.state == BatchState::Applied {
        let mut statuses = items
            .into_iter()
            .map(|item| {
                let risk = item.review_risk();
                let approval_status = item.approval_status();
                BatchItemStatus {
                    conflict_id: item.conflict_id,
                    evidence_hash: item.evidence_hash,
                    state: ItemState::Applied,
                    decision: item.decision,
                    risk,
                    approval_status,
                    approval_id: item.human_approval_id,
                    approval_action: item.human_approval_action,
                    approval_subject_digest: item.human_approval_subject_digest,
                }
            })
            .collect::<Vec<_>>();
        sort_batch_statuses(&mut statuses);
        return Ok(BatchStatus {
            digest: batch.approved_digest.clone(),
            ready: false,
            items: statuses,
            approval_status: batch.approval_status(),
            approval_id: batch.final_approval_id.clone(),
            approval_action: batch
                .final_approval_id
                .as_ref()
                .map(|_| "apply".to_string()),
            approval_subject_digest: batch.final_approval_subject_digest.clone(),
            batch,
        });
    }

    let current = current_conflicts
        .iter()
        .map(|conflict| (conflict.id.clone(), conflict))
        .collect::<BTreeMap<_, _>>();
    let overlapping = overlapping_new_conflict_ids(&items, current_conflicts);
    let mut statuses = items
        .iter()
        .map(|item| {
            let fresh = current
                .get(&item.conflict_id)
                .is_some_and(|conflict| conflict.evidence_hash == item.evidence_hash)
                && overlapping.is_empty();
            let state = if !fresh {
                ItemState::Stale
            } else if item.decision.is_some()
                && item.human_decided_by.is_some()
                && item.human_decided_at.is_some()
                && item.ledger_version == CURRENT_LEDGER_VERSION
                && item.human_approval_id.is_some()
                && item.human_approval_action.is_some()
                && item.human_approval_subject_digest.is_some()
            {
                ItemState::HumanDecided
            } else {
                ItemState::Unreviewed
            };
            BatchItemStatus {
                conflict_id: item.conflict_id.clone(),
                evidence_hash: item.evidence_hash.clone(),
                state,
                decision: item.decision,
                risk: item.review_risk(),
                approval_status: item.approval_status(),
                approval_id: item.human_approval_id.clone(),
                approval_action: item.human_approval_action.clone(),
                approval_subject_digest: item.human_approval_subject_digest.clone(),
            }
        })
        .collect::<Vec<_>>();
    sort_batch_statuses(&mut statuses);
    let ready = statuses
        .iter()
        .all(|status| status.state == ItemState::HumanDecided);
    let digest = if ready {
        Some(plan_batch(workspace, batch_id, current_conflicts)?.digest)
    } else {
        None
    };
    Ok(BatchStatus {
        approval_status: batch.approval_status(),
        approval_id: batch.final_approval_id.clone(),
        approval_action: batch
            .final_approval_id
            .as_ref()
            .map(|_| "apply".to_string()),
        approval_subject_digest: batch.final_approval_subject_digest.clone(),
        batch,
        items: statuses,
        ready,
        digest,
    })
}

fn sort_batch_statuses(statuses: &mut [BatchItemStatus]) {
    statuses.sort_by(|left, right| {
        left.risk
            .priority()
            .cmp(&right.risk.priority())
            .then_with(|| left.conflict_id.cmp(&right.conflict_id))
    });
}

pub fn validate_applied_outcome(
    workspace: &Workspace,
    batch_id: &str,
    current_conflicts: &[Conflict],
) -> Result<()> {
    let batch = load_batch(workspace, batch_id)?;
    if batch.state != BatchState::Applied {
        return Err(eyre!("conflict batch {batch_id} is not applied"));
    }
    let items = load_batch_items(workspace, &batch)?;
    for item in &items {
        let sources = item.memory_ids.iter().collect::<BTreeSet<_>>();
        let overlapping = current_conflicts
            .iter()
            .filter(|conflict| {
                conflict
                    .members
                    .iter()
                    .any(|member| sources.contains(&member.memory_id))
            })
            .collect::<Vec<_>>();
        match item.decision {
            Some(ConflictDecision::KeepBoth) => {
                let exact = overlapping.iter().find(|conflict| {
                    conflict.id == item.conflict_id
                        && conflict.evidence_hash == item.evidence_hash
                        && conflict.status == ConflictStatus::Accepted
                });
                if exact.is_none() || overlapping.len() != 1 {
                    return Err(eyre!(
                        "applied keep-both conflict {} no longer has its exact accepted outcome",
                        item.conflict_id
                    ));
                }
            }
            Some(
                ConflictDecision::KeepMemory
                | ConflictDecision::KeepFact
                | ConflictDecision::MarkHistorical,
            ) => {
                if !overlapping.is_empty() {
                    let ids = overlapping
                        .iter()
                        .map(|conflict| conflict.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(eyre!(
                        "applied resolution for {} no longer holds; overlapping conflicts: {ids}",
                        item.conflict_id
                    ));
                }
                validate_selected_outcome(workspace, item)?;
            }
            None => {
                return Err(eyre!(
                    "applied conflict batch {batch_id} contains an unreviewed item"
                ));
            }
        }
    }
    Ok(())
}

fn validate_selected_outcome(workspace: &Workspace, item: &ConflictBatchItem) -> Result<()> {
    let keep = item
        .keep
        .as_deref()
        .ok_or_else(|| eyre!("applied conflict {} has no kept source", item.conflict_id))?;
    match item.kind {
        ConflictKind::ExactActiveDuplicate => {
            for memory_id in &item.memory_ids {
                let source = memory::find_memory(workspace, memory_id, true)?;
                let expected = if memory_id == keep {
                    memory::MemoryStatus::Active
                } else {
                    memory::MemoryStatus::Archived
                };
                if source.metadata.status != expected {
                    return Err(eyre!(
                        "applied resolution for {} no longer keeps memory {}: source {} is {}, expected {}",
                        item.conflict_id,
                        keep,
                        memory_id,
                        source.metadata.status,
                        expected
                    ));
                }
            }
        }
        ConflictKind::ExclusiveCurrent => {
            let mut facts = BTreeMap::<String, SemanticFact>::new();
            for memory_id in &item.memory_ids {
                let source = memory::find_memory(workspace, memory_id, true)?;
                if source.metadata.status != memory::MemoryStatus::Active {
                    return Err(eyre!(
                        "applied resolution for {} no longer has active source memory {}",
                        item.conflict_id,
                        memory_id
                    ));
                }
                for fact in semantic::extract(&source)?.facts {
                    if item.fact_ids.contains(&fact.id)
                        && facts.insert(fact.id.clone(), fact).is_some()
                    {
                        return Err(eyre!(
                            "applied resolution for {} has duplicate fact evidence",
                            item.conflict_id
                        ));
                    }
                }
            }
            if facts.len() != item.fact_ids.len() {
                return Err(eyre!(
                    "applied resolution for {} is missing original fact evidence",
                    item.conflict_id
                ));
            }
            let kept = facts.get(keep).ok_or_else(|| {
                eyre!(
                    "applied resolution for {} is missing kept fact {}",
                    item.conflict_id,
                    keep
                )
            })?;
            let explicit_expiration = item.effective_at.as_deref().map(parse_i64).transpose()?;
            let mut competing = 0usize;
            for fact in facts.values() {
                if semantic::semantic_objects_match(kept, fact) {
                    if !semantic::fact_is_current(fact)? {
                        return Err(eyre!(
                            "applied resolution for {} no longer keeps fact {} current",
                            item.conflict_id,
                            fact.id
                        ));
                    }
                    continue;
                }
                competing += 1;
                let expired_at = fact.expired_at.as_deref().ok_or_else(|| {
                    eyre!(
                        "applied resolution for {} no longer expires competing fact {}",
                        item.conflict_id,
                        fact.id
                    )
                })?;
                let expired_at = semantic::parse_time_to_unix_seconds(expired_at)?;
                if explicit_expiration.is_some_and(|expected| expired_at != expected) {
                    return Err(eyre!(
                        "applied resolution for {} changed the approved expiration of fact {}",
                        item.conflict_id,
                        fact.id
                    ));
                }
                if semantic::fact_is_current(fact)? {
                    return Err(eyre!(
                        "applied resolution for {} leaves competing fact {} current",
                        item.conflict_id,
                        fact.id
                    ));
                }
            }
            if competing == 0 {
                return Err(eyre!(
                    "applied resolution for {} has no competing fact outcome",
                    item.conflict_id
                ));
            }
        }
    }
    Ok(())
}

pub fn mark_batch_applied_anchored(
    workspace: &Workspace,
    plan: &BatchPlan,
    approver: &str,
    approval_id: &str,
    approval_subject_digest: [u8; 32],
    approved_at: i64,
) -> Result<()> {
    validate_actor(approver, "approver")?;
    validate_approval_id(approval_id)?;
    if approved_at < 0 {
        return Err(eyre!(
            "approval approved_at must be non-negative Unix seconds"
        ));
    }
    if plan.batch.ledger_version != CURRENT_LEDGER_VERSION {
        return Err(eyre!(
            "legacy conflict batch {} cannot be applied without re-attestation",
            plan.batch.id
        ));
    }
    ensure_draft(&plan.batch)?;
    if plan.items.iter().any(|planned| {
        planned.item.ledger_version != CURRENT_LEDGER_VERSION
            || planned.item.human_approval_id.is_none()
            || planned.item.human_approval_action.is_none()
            || planned.item.human_approval_subject_digest.is_none()
    }) {
        return Err(eyre!(
            "conflict batch {} contains an unanchored human decision",
            plan.batch.id
        ));
    }
    let current_batch = load_batch(workspace, &plan.batch.id)?;
    if current_batch != plan.batch {
        return Err(eyre!(
            "conflict batch {} changed after it was planned",
            plan.batch.id
        ));
    }
    let mut current_items = load_batch_items(workspace, &current_batch)?;
    current_items.sort_by(|left, right| left.conflict_id.cmp(&right.conflict_id));
    let mut planned_items = plan
        .items
        .iter()
        .map(|planned| planned.item.clone())
        .collect::<Vec<_>>();
    planned_items.sort_by(|left, right| left.conflict_id.cmp(&right.conflict_id));
    if current_items != planned_items {
        return Err(eyre!(
            "conflict batch {} items changed after they were planned",
            plan.batch.id
        ));
    }
    let digest_items = planned_items.iter().collect::<Vec<_>>();
    let expected_digest = review_digest_items(&plan.batch, &digest_items);
    if plan.digest != expected_digest {
        return Err(eyre!(
            "conflict batch {} plan digest is inconsistent with its decisions",
            plan.batch.id
        ));
    }
    let expected_subject = apply_approval_subject_digest(plan, approver)?;
    if expected_subject != approval_subject_digest {
        return Err(eyre!(
            "conflict apply approval subject does not match the locked batch plan"
        ));
    }
    let approval_subject_digest = hex_digest(&approval_subject_digest);
    ensure_approval_id_unused(workspace, approval_id)?;

    let applied_at = approved_at.to_string();
    for planned in &plan.items {
        let mut event = HistoryEvent::from_item(
            "applied",
            &planned.item,
            Some(approver),
            planned.item.human_reason.as_deref(),
        );
        event.occurred_at = applied_at.clone();
        event.approval_id = Some(approval_id.to_string());
        event.approval_action = Some("apply".to_string());
        event.approval_subject_digest = Some(approval_subject_digest.clone());
        event.review_digest = Some(plan.digest.clone());
        event.body_refs = planned
            .item
            .memory_ids
            .iter()
            .map(|memory_id| {
                let memory = memory::find_memory(workspace, memory_id, true)?;
                Ok(format!("{}={}", memory_id, body_hash(&memory)))
            })
            .collect::<Result<Vec<_>>>()?;
        event.body_refs.sort();
        write_history_event(workspace, &event)?;
    }

    let mut batch = plan.batch.clone();
    batch.state = BatchState::Applied;
    batch.approved_digest = Some(plan.digest.clone());
    batch.final_approved_by = Some(approver.to_string());
    batch.final_approval_id = Some(approval_id.to_string());
    batch.final_approval_subject_digest = Some(approval_subject_digest);
    batch.applied_at = Some(applied_at);
    write_existing_regular(
        &batch_manifest_path(workspace, &batch.id)?,
        &render_batch(&batch),
        "conflict batch",
    )
}

pub fn archive_current_decision(workspace: &Workspace, conflict_id: &str) -> Result<bool> {
    validate_id(conflict_id, "conflict")?;
    let source = workspace.conflicts_dir().join(format!("{conflict_id}.md"));
    match transaction::transaction_path_entry(&source)? {
        transaction::TransactionPathEntry::Regular { bytes, .. } => {
            let raw = String::from_utf8(bytes).wrap_err_with(|| {
                format!("conflict decision {} is not valid UTF-8", source.display())
            })?;
            let event_id = semantic::strong_id("event", &format!("legacy\n{conflict_id}\n{raw}"));
            let dir = history_conflict_dir(workspace, conflict_id)?;
            workspace::ensure_regular_directory(&dir, "conflict history")?;
            let target = dir.join(format!("{event_id}.md"));
            write_new_or_identical(&target, &raw, "conflict history")?;
            transaction::remove_owned_file(&source).wrap_err_with(|| {
                format!("failed to archive conflict decision {}", source.display())
            })?;
            return Ok(true);
        }
        transaction::TransactionPathEntry::Absent => return Ok(false),
        transaction::TransactionPathEntry::Symlink { .. }
        | transaction::TransactionPathEntry::Directory => {
            return Err(eyre!(
                "conflict decision path {} must be a regular file",
                source.display()
            ));
        }
        transaction::TransactionPathEntry::Live => {}
    }
    match fs::symlink_metadata(&source) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(eyre!(
            "conflict decision path {} must be a regular file",
            source.display()
        )),
        Ok(_) => {
            let raw = fs::read_to_string(&source)?;
            let event_id = semantic::strong_id("event", &format!("legacy\n{conflict_id}\n{raw}"));
            let dir = history_conflict_dir(workspace, conflict_id)?;
            workspace::ensure_regular_directory(&dir, "conflict history")?;
            let target = dir.join(format!("{event_id}.md"));
            write_new_or_identical(&target, &raw, "conflict history")?;
            transaction::remove_owned_file(&source).wrap_err_with(|| {
                format!("failed to archive conflict decision {}", source.display())
            })?;
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).wrap_err_with(|| format!("failed to inspect {}", source.display())),
    }
}

pub fn history(
    workspace: &Workspace,
    conflict_id_or_prefix: Option<&str>,
) -> Result<Vec<HistorySummary>> {
    validate_history_append_only(workspace)?;
    load_reference_expectations(workspace)?;
    let root = history_dir(workspace);
    if !root.exists() {
        return Ok(Vec::new());
    }
    ensure_existing_regular_dir(&root, "conflict history")?;
    let mut directories = fs::read_dir(&root)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    directories.sort();
    if let Some(prefix) = conflict_id_or_prefix {
        if prefix.trim().is_empty() {
            return Err(eyre!("conflict id or prefix cannot be empty"));
        }
        directories.retain(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|id| id.starts_with(prefix))
        });
        if directories.len() > 1 {
            return Err(eyre!(
                "conflict history prefix {prefix:?} is ambiguous across {} conflicts",
                directories.len()
            ));
        }
    }

    let mut summaries = Vec::new();
    for directory in directories {
        ensure_existing_regular_dir(&directory, "conflict history")?;
        let conflict_id = directory
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| eyre!("conflict history directory name must be valid UTF-8"))?
            .to_string();
        let mut paths = fs::read_dir(&directory)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        paths.sort();
        for path in paths {
            if path.extension().is_none_or(|extension| extension != "md") {
                continue;
            }
            let raw = read_regular(&path, "conflict history")?;
            let (fields, _) = frontmatter::split_document(&raw)?;
            let event = frontmatter::get_optional_scalar(&fields, "event")?
                .unwrap_or_else(|| "legacy-decision".to_string());
            let ledger_version = frontmatter::get_optional_scalar(&fields, "version")?
                .as_deref()
                .map(str::parse::<u32>)
                .transpose()
                .map_err(|_| eyre!("conflict history version must be an unsigned integer"))?;
            let approval_id = frontmatter::get_optional_scalar(&fields, "approval_id")?;
            let approval_action = frontmatter::get_optional_scalar(&fields, "approval_action")?;
            let approval_subject_digest =
                frontmatter::get_optional_scalar(&fields, "approval_subject_digest")?;
            let approval_status = match ledger_version {
                None | Some(LEGACY_LEDGER_VERSION) => ApprovalAnchorStatus::LegacyUnanchored,
                Some(CURRENT_LEDGER_VERSION) if approval_id.is_some() => {
                    ApprovalAnchorStatus::Anchored
                }
                Some(CURRENT_LEDGER_VERSION) => ApprovalAnchorStatus::Unanchored,
                Some(_) => ApprovalAnchorStatus::Unanchored,
            };
            summaries.push(HistorySummary {
                path: path.display().to_string(),
                event,
                conflict_id: frontmatter::get_optional_scalar(&fields, "conflict_id")?
                    .unwrap_or_else(|| conflict_id.clone()),
                batch_id: frontmatter::get_optional_scalar(&fields, "batch_id")?,
                evidence_hash: frontmatter::get_optional_scalar(&fields, "evidence_hash")?,
                decision: frontmatter::get_optional_scalar(&fields, "decision")?,
                keep: frontmatter::get_optional_scalar(&fields, "keep")?,
                effective_at: frontmatter::get_optional_scalar(&fields, "effective_at")?,
                actor: frontmatter::get_optional_scalar(&fields, "actor")?,
                reason: frontmatter::get_optional_scalar(&fields, "reason")?,
                occurred_at: frontmatter::get_optional_scalar(&fields, "occurred_at")?
                    .or(frontmatter::get_optional_scalar(&fields, "accepted_at")?),
                recommendation_revision: frontmatter::get_optional_scalar(
                    &fields,
                    "recommendation_revision",
                )?
                .as_deref()
                .map(str::parse::<u64>)
                .transpose()
                .map_err(|_| eyre!("recommendation_revision must be an unsigned integer"))?,
                human_revision: frontmatter::get_optional_scalar(&fields, "human_revision")?
                    .as_deref()
                    .map(str::parse::<u64>)
                    .transpose()
                    .map_err(|_| eyre!("human_revision must be an unsigned integer"))?,
                ledger_version,
                approval_status,
                approval_id,
                approval_action,
                approval_subject_digest,
            });
        }
    }
    summaries.sort_by(|left, right| {
        let left_time = left
            .occurred_at
            .as_deref()
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(i64::MIN);
        let right_time = right
            .occurred_at
            .as_deref()
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(i64::MIN);
        left_time
            .cmp(&right_time)
            .then_with(|| history_event_order(&left.event).cmp(&history_event_order(&right.event)))
            .then_with(|| {
                left.recommendation_revision
                    .or(left.human_revision)
                    .unwrap_or_default()
                    .cmp(
                        &right
                            .recommendation_revision
                            .or(right.human_revision)
                            .unwrap_or_default(),
                    )
            })
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(summaries)
}

fn history_event_order(event: &str) -> u8 {
    match event {
        "created" => 0,
        "recommended" => 1,
        "human-decided" => 2,
        "applied" => 3,
        _ => 4,
    }
}

pub fn ensure_not_protected_prepared(
    workspace: &Workspace,
    prepared_head: Option<&str>,
    memory_id: &str,
) -> Result<()> {
    validate_history_append_only_at(workspace, workspace.root(), prepared_head)?;
    ensure_not_protected_in_ledger(workspace, memory_id)
}

fn ensure_not_protected_in_ledger(workspace: &Workspace, memory_id: &str) -> Result<()> {
    let expected = load_reference_expectations(workspace)?;
    if expected.unbound_legacy_records > 0 {
        return Err(eyre!(
            "hard delete is disabled because the vault has legacy conflict decisions without source references; migrate them with Git-backed operator review first"
        ));
    }
    if expected.memory_ids.contains(memory_id) {
        return Err(eyre!(
            "memory {memory_id} is permanently protected by the conflict decision ledger and cannot be hard-deleted"
        ));
    }
    Ok(())
}

pub fn validate_ledger(
    workspace: &Workspace,
    memories: &[Memory],
    extractions: &BTreeMap<String, SemanticExtraction>,
    conflicts: &[Conflict],
) -> Vec<DecisionDiagnostic> {
    let result = (|| {
        validate_history_append_only(workspace)?;
        let expected = load_reference_expectations(workspace)?;
        let memories = memories
            .iter()
            .map(|memory| (memory.metadata.id.clone(), memory))
            .collect::<BTreeMap<_, _>>();
        for memory_id in &expected.memory_ids {
            if !memories.contains_key(memory_id) {
                return Err(eyre!(
                    "conflict ledger references missing source memory {memory_id}"
                ));
            }
        }
        for (memory_id, hashes) in &expected.body_hashes {
            let memory = memories
                .get(memory_id)
                .ok_or_else(|| eyre!("conflict ledger source {memory_id} is missing"))?;
            if !hashes.contains(&body_hash(memory)) {
                return Err(eyre!(
                    "conflict ledger source body changed for memory {memory_id}"
                ));
            }
        }
        for (memory_id, hash) in &expected.provenance_hashes {
            let memory = memories
                .get(memory_id)
                .ok_or_else(|| eyre!("conflict ledger source {memory_id} is missing"))?;
            if provenance_hash(memory) != *hash {
                return Err(eyre!(
                    "conflict ledger source provenance changed for memory {memory_id}"
                ));
            }
        }
        let facts = extractions
            .values()
            .flat_map(|extraction| extraction.facts.iter())
            .map(|fact| (fact.id.clone(), fact))
            .collect::<BTreeMap<_, _>>();
        for (fact_id, hash) in &expected.fact_hashes {
            let fact = facts
                .get(fact_id)
                .ok_or_else(|| eyre!("conflict ledger references missing fact {fact_id}"))?;
            if fact_claim_hash(fact) != *hash {
                return Err(eyre!(
                    "conflict ledger source claim changed for fact {fact_id}"
                ));
            }
        }
        for batch_id in &expected.applied_batch_ids {
            validate_applied_outcome(workspace, batch_id, conflicts)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Vec::new(),
        Err(err) => vec![DecisionDiagnostic {
            path: workspace.conflicts_dir().display().to_string(),
            message: format!("conflict decision ledger is invalid: {err:#}"),
        }],
    }
}

pub fn recommendation_for(item: &ConflictBatchItem) -> Option<HumanDecisionInput> {
    let decision = item.recommended_decision?;
    let effective_at = item
        .recommended_at
        .as_deref()
        .map(parse_i64)
        .transpose()
        .ok()?;
    let effective_at = if decision == ConflictDecision::KeepFact && effective_at.is_none() {
        Some(semantic::now_unix_seconds())
    } else {
        effective_at
    };
    Some(HumanDecisionInput {
        conflict_id: item.conflict_id.clone(),
        expected_recommendation_revision: item.recommendation_revision,
        expected_human_revision: item.human_revision,
        decision,
        keep: item.recommended_keep.clone(),
        effective_at,
        reason: None,
    })
}

pub fn parse_human_choice(
    item: &ConflictBatchItem,
    input: &str,
) -> Result<Option<HumanDecisionInput>> {
    let input = input.trim();
    if input.is_empty() {
        return Err(eyre!(
            "blank input does not accept a recommendation; choose an explicit action"
        ));
    }
    if input == "defer" {
        return Ok(None);
    }
    if input == "recommend" {
        return recommendation_for(item)
            .map(Some)
            .ok_or_else(|| eyre!("conflict {} has no recommendation", item.conflict_id));
    }
    if input == "keep-both" {
        return Ok(Some(HumanDecisionInput {
            conflict_id: item.conflict_id.clone(),
            expected_recommendation_revision: item.recommendation_revision,
            expected_human_revision: item.human_revision,
            decision: ConflictDecision::KeepBoth,
            keep: None,
            effective_at: None,
            reason: None,
        }));
    }
    let parts = input.split_whitespace().collect::<Vec<_>>();
    match parts.as_slice() {
        ["keep", selector] | ["keep-memory", selector] => Ok(Some(HumanDecisionInput {
            conflict_id: item.conflict_id.clone(),
            expected_recommendation_revision: item.recommendation_revision,
            expected_human_revision: item.human_revision,
            decision: if item.kind == ConflictKind::ExactActiveDuplicate {
                ConflictDecision::KeepMemory
            } else {
                ConflictDecision::KeepFact
            },
            keep: Some((*selector).to_string()),
            effective_at: (item.kind == ConflictKind::ExclusiveCurrent)
                .then(semantic::now_unix_seconds),
            reason: None,
        })),
        ["keep-fact", selector] => Ok(Some(HumanDecisionInput {
            conflict_id: item.conflict_id.clone(),
            expected_recommendation_revision: item.recommendation_revision,
            expected_human_revision: item.human_revision,
            decision: ConflictDecision::KeepFact,
            keep: Some((*selector).to_string()),
            effective_at: Some(semantic::now_unix_seconds()),
            reason: None,
        })),
        ["historical", selector] | ["mark-historical", selector] => Ok(Some(HumanDecisionInput {
            conflict_id: item.conflict_id.clone(),
            expected_recommendation_revision: item.recommendation_revision,
            expected_human_revision: item.human_revision,
            decision: ConflictDecision::MarkHistorical,
            keep: Some((*selector).to_string()),
            effective_at: Some(semantic::now_unix_seconds()),
            reason: None,
        })),
        ["historical", selector, at] | ["mark-historical", selector, at] => {
            Ok(Some(HumanDecisionInput {
                conflict_id: item.conflict_id.clone(),
                expected_recommendation_revision: item.recommendation_revision,
                expected_human_revision: item.human_revision,
                decision: ConflictDecision::MarkHistorical,
                keep: Some((*selector).to_string()),
                effective_at: Some(semantic::parse_time_to_unix_seconds(at)?),
                reason: None,
            }))
        }
        _ => Err(eyre!(
            "unknown review choice {input:?}; use recommend, keep-both, keep <id>, historical <fact-id> [time], or defer"
        )),
    }
}

fn capture_item(
    workspace: &Workspace,
    batch_id: &str,
    conflict: &Conflict,
) -> Result<ConflictBatchItem> {
    let mut memory_ids = Vec::new();
    let mut fact_ids = Vec::new();
    let mut body_refs = Vec::new();
    let mut provenance_refs = Vec::new();
    let mut fact_refs = Vec::new();
    let mut risk = Risk::Normal;
    for member in &conflict.members {
        let source = memory::find_memory(workspace, &member.memory_id, true)?;
        if source.metadata.tags.iter().any(|tag| tag == "critical") {
            risk = Risk::Critical;
        }
        memory_ids.push(member.memory_id.clone());
        provenance_refs.push(format!("{}={}", member.memory_id, provenance_hash(&source)));
        body_refs.push(format!("{}={}", member.memory_id, body_hash(&source)));
        if let Some(fact) = &member.fact {
            let extraction = semantic::extract(&source)?;
            let semantic_fact = extraction
                .facts
                .iter()
                .find(|candidate| candidate.id == fact.id)
                .ok_or_else(|| {
                    eyre!(
                        "fact {} disappeared from source memory {}",
                        fact.id,
                        member.memory_id
                    )
                })?;
            fact_ids.push(fact.id.clone());
            fact_refs.push(format!("{}={}", fact.id, fact_claim_hash(semantic_fact)));
        }
    }
    memory_ids.sort();
    memory_ids.dedup();
    fact_ids.sort();
    fact_ids.dedup();
    body_refs.sort();
    body_refs.dedup();
    provenance_refs.sort();
    provenance_refs.dedup();
    fact_refs.sort();
    fact_refs.dedup();
    Ok(ConflictBatchItem {
        ledger_version: CURRENT_LEDGER_VERSION,
        batch_id: batch_id.to_string(),
        conflict_id: conflict.id.clone(),
        evidence_hash: conflict.evidence_hash.clone(),
        kind: conflict.kind,
        risk,
        recommended_risk: None,
        memory_ids,
        fact_ids,
        body_refs,
        provenance_refs,
        fact_refs,
        recommended_decision: None,
        recommended_keep: None,
        recommended_at: None,
        recommendation_reason: None,
        recommended_by: None,
        recommendation_at: None,
        recommendation_revision: 0,
        decision: None,
        keep: None,
        effective_at: None,
        human_reason: None,
        human_decided_by: None,
        human_approval_id: None,
        human_approval_action: None,
        human_approval_subject_digest: None,
        human_decided_at: None,
        human_revision: 0,
    })
}

fn validate_choice(
    item: &ConflictBatchItem,
    decision: ConflictDecision,
    keep: Option<&str>,
    effective_at: Option<i64>,
) -> Result<(Option<String>, Option<i64>)> {
    let now = semantic::now_unix_seconds();
    if effective_at.is_some_and(|value| value > now) {
        return Err(eyre!(
            "conflict expiration time {} is in the future; choose a time at or before {now}",
            effective_at.unwrap()
        ));
    }
    match (item.kind, decision) {
        (_, ConflictDecision::KeepBoth) => {
            if keep.is_some() || effective_at.is_some() {
                return Err(eyre!("keep-both does not accept a selector or time"));
            }
            Ok((None, None))
        }
        (ConflictKind::ExactActiveDuplicate, ConflictDecision::KeepMemory) => {
            if effective_at.is_some() {
                return Err(eyre!("keep-memory does not accept an effective time"));
            }
            let keep = select_id(
                &item.memory_ids,
                required(keep, "memory selector")?,
                "memory",
            )?;
            Ok((Some(keep), None))
        }
        (ConflictKind::ExclusiveCurrent, ConflictDecision::KeepFact) => {
            let keep = select_id(&item.fact_ids, required(keep, "fact selector")?, "fact")?;
            Ok((Some(keep), effective_at))
        }
        (ConflictKind::ExclusiveCurrent, ConflictDecision::MarkHistorical) => {
            let keep = select_id(&item.fact_ids, required(keep, "fact selector")?, "fact")?;
            let effective_at = effective_at
                .ok_or_else(|| eyre!("mark-historical requires an explicit effective time"))?;
            Ok((Some(keep), Some(effective_at)))
        }
        (ConflictKind::ExactActiveDuplicate, other) => Err(eyre!(
            "decision {} is not valid for duplicate conflict {}",
            other,
            item.conflict_id
        )),
        (ConflictKind::ExclusiveCurrent, other) => Err(eyre!(
            "decision {} is not valid for exclusive-current conflict {}",
            other,
            item.conflict_id
        )),
    }
}

fn select_id(candidates: &[String], selector: &str, label: &str) -> Result<String> {
    if selector.trim().is_empty() {
        return Err(eyre!("{label} selector cannot be empty"));
    }
    if let Some(candidate) = candidates.iter().find(|candidate| *candidate == selector) {
        return Ok(candidate.clone());
    }
    let matches = candidates
        .iter()
        .filter(|candidate| candidate.starts_with(selector))
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Err(eyre!(
            "{selector:?} does not identify a {label} in this conflict"
        )),
        [candidate] => Ok((*candidate).clone()),
        _ => Err(eyre!(
            "{label} prefix {selector:?} is ambiguous in this conflict"
        )),
    }
}

fn validate_no_overlapping_items(items: &[ConflictBatchItem]) -> Result<()> {
    let mut owners = BTreeMap::<String, String>::new();
    for item in items {
        for memory_id in &item.memory_ids {
            if let Some(existing) = owners.insert(memory_id.clone(), item.conflict_id.clone())
                && existing != item.conflict_id
            {
                return Err(eyre!(
                    "batch conflicts {} and {} overlap source memory {}; split them into ordered batches",
                    existing,
                    item.conflict_id,
                    memory_id
                ));
            }
        }
    }
    Ok(())
}

fn validate_no_new_overlaps(
    items: &[ConflictBatchItem],
    current_conflicts: &[Conflict],
) -> Result<()> {
    let overlaps = overlapping_new_conflict_ids(items, current_conflicts);
    if overlaps.is_empty() {
        return Ok(());
    }
    Err(eyre!(
        "new conflicts overlap sources frozen in this batch: {}; batch is stale",
        overlaps.into_iter().collect::<Vec<_>>().join(", ")
    ))
}

fn overlapping_new_conflict_ids(
    items: &[ConflictBatchItem],
    current_conflicts: &[Conflict],
) -> BTreeSet<String> {
    let batch_ids = items
        .iter()
        .map(|item| item.conflict_id.as_str())
        .collect::<BTreeSet<_>>();
    let batch_sources = items
        .iter()
        .flat_map(|item| item.memory_ids.iter().cloned())
        .collect::<BTreeSet<_>>();
    current_conflicts
        .iter()
        .filter(|conflict| !batch_ids.contains(conflict.id.as_str()))
        .filter(|conflict| {
            conflict
                .members
                .iter()
                .any(|member| batch_sources.contains(&member.memory_id))
        })
        .map(|conflict| conflict.id.clone())
        .collect()
}

fn review_digest(batch: &ConflictBatch, items: &[PlannedItem]) -> String {
    let items = items
        .iter()
        .map(|planned| &planned.item)
        .collect::<Vec<_>>();
    review_digest_items(batch, &items)
}

fn review_digest_items(batch: &ConflictBatch, items: &[&ConflictBatchItem]) -> String {
    if batch.ledger_version == LEGACY_LEDGER_VERSION {
        return legacy_review_digest_items(batch, items);
    }
    let mut items = items.to_vec();
    items.sort_by(|left, right| left.conflict_id.cmp(&right.conflict_id));
    let mut canonical = format!("version:{CURRENT_LEDGER_VERSION}\nbatch:{}", batch.id);
    for item in items {
        canonical.push_str(&format!(
            "\nconflict:{}\nevidence:{}\nintrinsic-risk:{}\nrecommended-risk:{}\nreview-risk:{}\nrecommendation:{}\nrecommended-keep:{}\nrecommended-at:{}\nrecommendation-reason:{}\nrecommended-by:{}\nrecommendation-at:{}\nrecommendation-revision:{}\ndecision:{}\nkeep:{}\nat:{}\nhuman-reason:{}\nhuman-approval-id:{}\nhuman-approval-action:{}\nhuman-approval-subject-digest:{}\ndecided-at:{}\nhuman-revision:{}",
            item.conflict_id,
            item.evidence_hash,
            item.risk.label(),
            item.recommended_risk.map(Risk::label).unwrap_or(""),
            item.review_risk().label(),
            item.recommended_decision
                .map(|decision| decision.to_string())
                .unwrap_or_default(),
            item.recommended_keep.as_deref().unwrap_or(""),
            item.recommended_at.as_deref().unwrap_or(""),
            item.recommendation_reason.as_deref().unwrap_or(""),
            item.recommended_by.as_deref().unwrap_or(""),
            item.recommendation_at.as_deref().unwrap_or(""),
            item.recommendation_revision,
            item.decision
                .map(|decision| decision.to_string())
                .unwrap_or_else(|| "<missing>".to_string()),
            item.keep.as_deref().unwrap_or(""),
            item.effective_at.as_deref().unwrap_or(""),
            item.human_reason.as_deref().unwrap_or(""),
            item.human_approval_id.as_deref().unwrap_or("<missing>"),
            item.human_approval_action.as_deref().unwrap_or("<missing>"),
            item.human_approval_subject_digest
                .as_deref()
                .unwrap_or("<missing>"),
            item.human_decided_at.as_deref().unwrap_or(""),
            item.human_revision
        ));
    }
    semantic::strong_id("review", &canonical)
}

fn legacy_review_digest_items(batch: &ConflictBatch, items: &[&ConflictBatchItem]) -> String {
    let mut canonical = format!("version:{LEGACY_LEDGER_VERSION}\nbatch:{}", batch.id);
    for item in items {
        canonical.push_str(&format!(
            "\nconflict:{}\nevidence:{}\nintrinsic-risk:{}\nrecommended-risk:{}\nreview-risk:{}\nrecommendation:{}\nrecommended-keep:{}\nrecommended-at:{}\nrecommendation-reason:{}\nrecommended-by:{}\nrecommendation-at:{}\nrecommendation-revision:{}\ndecision:{}\nkeep:{}\nat:{}\nhuman-reason:{}\nhuman:{}\ndecided-at:{}\nhuman-revision:{}",
            item.conflict_id,
            item.evidence_hash,
            item.risk.label(),
            item.recommended_risk.map(Risk::label).unwrap_or(""),
            item.review_risk().label(),
            item.recommended_decision
                .map(|decision| decision.to_string())
                .unwrap_or_default(),
            item.recommended_keep.as_deref().unwrap_or(""),
            item.recommended_at.as_deref().unwrap_or(""),
            item.recommendation_reason.as_deref().unwrap_or(""),
            item.recommended_by.as_deref().unwrap_or(""),
            item.recommendation_at.as_deref().unwrap_or(""),
            item.recommendation_revision,
            item.decision
                .map(|decision| decision.to_string())
                .unwrap_or_else(|| "<missing>".to_string()),
            item.keep.as_deref().unwrap_or(""),
            item.effective_at.as_deref().unwrap_or(""),
            item.human_reason.as_deref().unwrap_or(""),
            item.human_decided_by.as_deref().unwrap_or(""),
            item.human_decided_at.as_deref().unwrap_or(""),
            item.human_revision
        ));
    }
    semantic::strong_id("review", &canonical)
}

#[derive(Clone, Debug)]
struct ReviewApprovalSubjectItem {
    conflict_id: String,
    evidence_hash: String,
    kind: ConflictKind,
    risk: Risk,
    recommended_risk: Option<Risk>,
    memory_ids: Vec<String>,
    body_refs: Vec<String>,
    provenance_refs: Vec<String>,
    fact_refs: Vec<String>,
    recommended_decision: Option<ConflictDecision>,
    recommended_keep: Option<String>,
    recommended_at: Option<String>,
    recommendation_reason: Option<String>,
    recommended_by: Option<String>,
    recommendation_at: Option<String>,
    recommendation_revision: u64,
    current_decision: Option<ConflictDecision>,
    current_keep: Option<String>,
    current_effective_at: Option<String>,
    current_human_reason: Option<String>,
    current_claimed_actor: Option<String>,
    current_human_decided_at: Option<String>,
    current_human_approval_id: Option<String>,
    current_human_approval_action: Option<String>,
    current_human_approval_subject_digest: Option<String>,
    current_human_revision: u64,
    decision: ConflictDecision,
    keep: Option<String>,
    effective_at: Option<String>,
    human_reason: Option<String>,
}

fn review_subject_digest_from_items(
    batch_id: &str,
    action: &str,
    claimed_actor: &str,
    mut items: Vec<ReviewApprovalSubjectItem>,
) -> Result<[u8; 32]> {
    validate_id(batch_id, "batch")?;
    validate_review_approval_action(action)?;
    validate_actor(claimed_actor, "claimed reviewer")?;
    if items.is_empty() {
        return Err(eyre!("a conflict review approval must contain a decision"));
    }
    items.sort_by(|left, right| left.conflict_id.cmp(&right.conflict_id));
    if items
        .windows(2)
        .any(|pair| pair[0].conflict_id == pair[1].conflict_id)
    {
        return Err(eyre!(
            "a conflict review approval contains the same conflict more than once"
        ));
    }
    match action {
        "accept" if items.len() != 1 || items[0].decision != ConflictDecision::KeepBoth => {
            return Err(eyre!(
                "accept approval must contain exactly one keep-both decision"
            ));
        }
        "resolve" if items.len() != 1 || items[0].decision == ConflictDecision::KeepBoth => {
            return Err(eyre!(
                "resolve approval must contain exactly one resolving decision"
            ));
        }
        _ => {}
    }

    let mut canonical = Vec::new();
    append_subject_field(&mut canonical, "schema", "rem-conflict-review-subject-v2");
    append_subject_field(&mut canonical, "action", action);
    append_subject_field(&mut canonical, "claimed-actor", claimed_actor);
    append_subject_field(
        &mut canonical,
        "target-ledger-version",
        &CURRENT_LEDGER_VERSION.to_string(),
    );
    append_subject_field(&mut canonical, "batch-id", batch_id);
    append_subject_field(&mut canonical, "decision-count", &items.len().to_string());
    for item in items {
        validate_id(&item.conflict_id, "conflict")?;
        validate_id(&item.evidence_hash, "evidence")?;
        validate_optional_reason(item.human_reason.as_deref(), "human reason")?;
        append_subject_field(&mut canonical, "conflict-id", &item.conflict_id);
        append_subject_field(&mut canonical, "evidence-hash", &item.evidence_hash);
        append_subject_field(&mut canonical, "kind", item.kind.label());
        append_subject_field(&mut canonical, "intrinsic-risk", item.risk.label());
        append_subject_field(
            &mut canonical,
            "recommended-risk",
            item.recommended_risk.map(Risk::label).unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "review-risk",
            combined_review_risk(item.risk, item.recommended_risk).label(),
        );
        append_sorted_subject_values(&mut canonical, "memory-id", item.memory_ids)?;
        append_sorted_subject_values(&mut canonical, "body-ref", item.body_refs)?;
        append_sorted_subject_values(&mut canonical, "provenance-ref", item.provenance_refs)?;
        append_sorted_subject_values(&mut canonical, "fact-ref", item.fact_refs)?;
        append_subject_field(
            &mut canonical,
            "recommended-decision",
            &item
                .recommended_decision
                .map(|value| value.to_string())
                .unwrap_or_default(),
        );
        append_subject_field(
            &mut canonical,
            "recommended-keep",
            item.recommended_keep.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "recommended-at",
            item.recommended_at.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "recommendation-reason",
            item.recommendation_reason.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "recommended-by",
            item.recommended_by.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "recommendation-at",
            item.recommendation_at.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "recommendation-revision",
            &item.recommendation_revision.to_string(),
        );
        append_subject_field(
            &mut canonical,
            "current-human-revision",
            &item.current_human_revision.to_string(),
        );
        append_subject_field(
            &mut canonical,
            "current-decision",
            &item
                .current_decision
                .map(|value| value.to_string())
                .unwrap_or_default(),
        );
        append_subject_field(
            &mut canonical,
            "current-keep",
            item.current_keep.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "current-effective-at",
            item.current_effective_at.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "current-human-reason",
            item.current_human_reason.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "current-claimed-actor",
            item.current_claimed_actor.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "current-human-decided-at",
            item.current_human_decided_at.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "current-human-approval-id",
            item.current_human_approval_id.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "current-human-approval-action",
            item.current_human_approval_action.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "current-human-approval-subject-digest",
            item.current_human_approval_subject_digest
                .as_deref()
                .unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "expected-recommendation-revision",
            &item.recommendation_revision.to_string(),
        );
        append_subject_field(
            &mut canonical,
            "expected-human-revision",
            &item.current_human_revision.to_string(),
        );
        let result_revision = item
            .current_human_revision
            .checked_add(1)
            .ok_or_else(|| eyre!("human decision revision overflow"))?;
        append_subject_field(
            &mut canonical,
            "result-human-revision",
            &result_revision.to_string(),
        );
        append_subject_field(&mut canonical, "decision", item.decision.label());
        append_subject_field(&mut canonical, "keep", item.keep.as_deref().unwrap_or(""));
        append_subject_field(
            &mut canonical,
            "effective-at",
            item.effective_at.as_deref().unwrap_or(""),
        );
        append_subject_field(
            &mut canonical,
            "human-reason",
            item.human_reason.as_deref().unwrap_or(""),
        );
    }
    Ok(domain_sha256(
        b"rem\0conflict-review-approval-subject\0v2\0",
        &canonical,
    ))
}

fn combined_review_risk(risk: Risk, recommended_risk: Option<Risk>) -> Risk {
    match (risk, recommended_risk) {
        (Risk::Critical, _) | (_, Some(Risk::Critical)) => Risk::Critical,
        (Risk::Uncertain, _) | (_, Some(Risk::Uncertain)) => Risk::Uncertain,
        _ => Risk::Normal,
    }
}

fn append_sorted_subject_values(
    target: &mut Vec<u8>,
    key: &str,
    mut values: Vec<String>,
) -> Result<()> {
    values.sort();
    if values.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(eyre!("approval subject {key} values must be unique"));
    }
    append_subject_field(target, &format!("{key}-count"), &values.len().to_string());
    for value in values {
        append_subject_field(target, key, &value);
    }
    Ok(())
}

pub fn review_approval_subject_digest(
    batch: &ConflictBatch,
    items: &[ConflictBatchItem],
    decisions: &[HumanDecisionInput],
    action: &str,
    claimed_actor: &str,
) -> Result<[u8; 32]> {
    validate_review_approval_action(action)?;
    validate_actor(claimed_actor, "claimed reviewer")?;
    if decisions.is_empty() {
        return Err(eyre!("a conflict review approval must contain a decision"));
    }
    let declared = batch.conflict_ids.iter().cloned().collect::<BTreeSet<_>>();
    let mut by_id = BTreeMap::new();
    for item in items {
        if item.batch_id != batch.id || !declared.contains(&item.conflict_id) {
            return Err(eyre!(
                "conflict item {} does not belong to batch {}",
                item.conflict_id,
                batch.id
            ));
        }
        if by_id.insert(item.conflict_id.clone(), item).is_some() {
            return Err(eyre!(
                "duplicate conflict item {} in approval subject",
                item.conflict_id
            ));
        }
    }
    if by_id.keys().cloned().collect::<BTreeSet<_>>() != declared {
        return Err(eyre!(
            "approval subject item set does not match batch {}",
            batch.id
        ));
    }
    let mut decisions_by_id = BTreeMap::new();
    for decision in decisions {
        if decisions_by_id
            .insert(decision.conflict_id.clone(), decision)
            .is_some()
        {
            return Err(eyre!(
                "duplicate human decision for conflict {}",
                decision.conflict_id
            ));
        }
    }

    let mut subject_items = Vec::with_capacity(decisions_by_id.len());
    for (conflict_id, decision) in decisions_by_id {
        let item = by_id.get(&conflict_id).ok_or_else(|| {
            eyre!(
                "human decision references conflict {conflict_id} outside batch {}",
                batch.id
            )
        })?;
        if decision.expected_recommendation_revision != item.recommendation_revision
            || decision.expected_human_revision != item.human_revision
        {
            return Err(eyre!(
                "conflict {conflict_id} changed before its approval subject was constructed"
            ));
        }
        validate_optional_reason(decision.reason.as_deref(), "human reason")?;
        let (keep, effective_at) = validate_choice(
            item,
            decision.decision,
            decision.keep.as_deref(),
            decision.effective_at,
        )?;
        subject_items.push(ReviewApprovalSubjectItem {
            conflict_id,
            evidence_hash: item.evidence_hash.clone(),
            kind: item.kind,
            risk: item.risk,
            recommended_risk: item.recommended_risk,
            memory_ids: item.memory_ids.clone(),
            body_refs: item.body_refs.clone(),
            provenance_refs: item.provenance_refs.clone(),
            fact_refs: item.fact_refs.clone(),
            recommended_decision: item.recommended_decision,
            recommended_keep: item.recommended_keep.clone(),
            recommended_at: item.recommended_at.clone(),
            recommendation_reason: item.recommendation_reason.clone(),
            recommended_by: item.recommended_by.clone(),
            recommendation_at: item.recommendation_at.clone(),
            recommendation_revision: item.recommendation_revision,
            current_decision: item.decision,
            current_keep: item.keep.clone(),
            current_effective_at: item.effective_at.clone(),
            current_human_reason: item.human_reason.clone(),
            current_claimed_actor: item.human_decided_by.clone(),
            current_human_decided_at: item.human_decided_at.clone(),
            current_human_approval_id: item.human_approval_id.clone(),
            current_human_approval_action: item.human_approval_action.clone(),
            current_human_approval_subject_digest: item.human_approval_subject_digest.clone(),
            current_human_revision: item.human_revision,
            decision: decision.decision,
            keep,
            effective_at: effective_at.map(|value| value.to_string()),
            human_reason: decision.reason.clone(),
        });
    }
    review_subject_digest_from_items(&batch.id, action, claimed_actor, subject_items)
}

pub fn apply_approval_subject_digest(plan: &BatchPlan, claimed_actor: &str) -> Result<[u8; 32]> {
    let items = plan
        .items
        .iter()
        .map(|planned| {
            Ok((
                planned.item.conflict_id.clone(),
                planned.item.human_approval_id.clone().ok_or_else(|| {
                    eyre!(
                        "conflict {} is missing its human approval id",
                        planned.item.conflict_id
                    )
                })?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    apply_subject_digest_from_parts(&plan.batch.id, &plan.digest, claimed_actor, items)
}

fn apply_subject_digest_from_parts(
    batch_id: &str,
    review_digest: &str,
    claimed_actor: &str,
    mut items: Vec<(String, String)>,
) -> Result<[u8; 32]> {
    validate_id(batch_id, "batch")?;
    validate_id(review_digest, "review")?;
    validate_actor(claimed_actor, "claimed approver")?;
    if items.is_empty() {
        return Err(eyre!("a conflict apply approval must contain an item"));
    }
    items.sort_by(|left, right| left.0.cmp(&right.0));
    if items.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(eyre!(
            "a conflict apply approval contains the same conflict more than once"
        ));
    }
    let mut canonical = Vec::new();
    append_subject_field(&mut canonical, "schema", "rem-conflict-apply-subject-v1");
    append_subject_field(&mut canonical, "claimed-actor", claimed_actor);
    append_subject_field(
        &mut canonical,
        "ledger-version",
        &CURRENT_LEDGER_VERSION.to_string(),
    );
    append_subject_field(&mut canonical, "batch-id", batch_id);
    append_subject_field(&mut canonical, "review-digest", review_digest);
    append_subject_field(&mut canonical, "item-count", &items.len().to_string());
    for (conflict_id, approval_id) in items {
        validate_id(&conflict_id, "conflict")?;
        validate_approval_id(&approval_id)?;
        append_subject_field(&mut canonical, "conflict-id", &conflict_id);
        append_subject_field(&mut canonical, "human-approval-id", &approval_id);
    }
    Ok(domain_sha256(
        b"rem\0conflict-apply-approval-subject\0v1\0",
        &canonical,
    ))
}

fn append_subject_field(target: &mut Vec<u8>, key: &str, value: &str) {
    target.extend_from_slice(key.len().to_string().as_bytes());
    target.push(b':');
    target.extend_from_slice(key.as_bytes());
    target.push(b'=');
    target.extend_from_slice(value.len().to_string().as_bytes());
    target.push(b':');
    target.extend_from_slice(value.as_bytes());
    target.push(b'\n');
}

fn domain_sha256(domain: &[u8], canonical: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(canonical);
    hasher.finalize().into()
}

fn body_hash(memory: &Memory) -> String {
    semantic::strong_id("body", &memory::canonical_body(&memory.body))
}

fn provenance_hash(memory: &Memory) -> String {
    let metadata = &memory.metadata;
    let mut tags = metadata.tags.clone();
    tags.sort();
    tags.dedup();
    semantic::strong_id(
        "provenance",
        &format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
            metadata.id,
            metadata.memory_type,
            metadata.scope,
            metadata.kind,
            metadata.created_at,
            metadata.title.as_deref().unwrap_or(""),
            metadata.source.as_deref().unwrap_or(""),
            metadata.source_id.as_deref().unwrap_or(""),
            metadata.agent.as_deref().unwrap_or(""),
            metadata.session.as_deref().unwrap_or(""),
            tags.join("\u{1f}"),
            metadata.promoted_from.as_deref().unwrap_or(""),
            metadata.confidence.as_deref().unwrap_or(""),
            metadata.supersedes.join("\u{1f}")
        ),
    )
}

fn fact_claim_hash(fact: &SemanticFact) -> String {
    semantic::strong_id(
        "claim",
        &format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
            fact.id,
            fact.source_memory_id,
            fact.subject_id,
            fact.relation,
            fact.object_id.as_deref().unwrap_or(""),
            fact.object_value,
            fact.valid_from.as_deref().unwrap_or(""),
            fact.valid_to.as_deref().unwrap_or(""),
            fact.learned_at,
            fact.confidence
                .map(|value| value.to_string())
                .unwrap_or_default()
        ),
    )
}

fn load_reference_expectations(workspace: &Workspace) -> Result<ReferenceExpectations> {
    let mut expected = ReferenceExpectations::default();
    let mut batches = BTreeMap::<String, ConflictBatch>::new();
    let mut items = BTreeMap::<(String, String), ConflictBatchItem>::new();
    let mut histories = Vec::<StructuredHistory>::new();
    let mut legacy_records = Vec::<(String, String)>::new();
    let root = workspace.conflicts_dir();
    match transaction::transaction_path_entry(&root)? {
        transaction::TransactionPathEntry::Live if !root.exists() => return Ok(expected),
        transaction::TransactionPathEntry::Live | transaction::TransactionPathEntry::Directory => {}
        transaction::TransactionPathEntry::Absent => return Ok(expected),
        transaction::TransactionPathEntry::Regular { .. }
        | transaction::TransactionPathEntry::Symlink { .. } => {
            return Err(eyre!(
                "conflict ledger path {} must be a regular directory",
                root.display()
            ));
        }
    }
    let mut paths = Vec::new();
    collect_markdown_files(&root, &mut paths)?;
    paths.sort();
    for path in paths {
        let raw = read_regular(&path, "conflict ledger")?;
        let (fields, _) = frontmatter::split_document(&raw)
            .wrap_err_with(|| format!("invalid conflict ledger {}", path.display()))?;
        match frontmatter::get_optional_scalar(&fields, "record_type")?.as_deref() {
            Some("conflict-batch") => {
                let batch = parse_batch(&path, &raw)
                    .wrap_err_with(|| format!("invalid batch ledger {}", path.display()))?;
                if path != batch_manifest_path(workspace, &batch.id)? {
                    return Err(eyre!(
                        "conflict batch {} is stored outside its canonical path",
                        path.display()
                    ));
                }
                if batches.insert(batch.id.clone(), batch).is_some() {
                    return Err(eyre!("duplicate conflict batch record in the ledger"));
                }
            }
            Some("conflict-batch-item") => {
                let item = parse_item(&path, &raw)
                    .wrap_err_with(|| format!("invalid batch item ledger {}", path.display()))?;
                if path != batch_item_path(workspace, &item.batch_id, &item.conflict_id)? {
                    return Err(eyre!(
                        "conflict batch item {} is stored outside its canonical path",
                        path.display()
                    ));
                }
                let key = (item.batch_id.clone(), item.conflict_id.clone());
                if items.insert(key, item).is_some() {
                    return Err(eyre!("duplicate conflict batch item in the ledger"));
                }
            }
            Some("conflict-history") => histories.push(
                parse_history_record(workspace, &path, &raw, &fields)
                    .wrap_err_with(|| format!("invalid history ledger {}", path.display()))?,
            ),
            Some(other) => {
                return Err(eyre!(
                    "unknown conflict ledger record_type {other:?} in {}",
                    path.display()
                ));
            }
            None => {
                // Legacy top-level keep-both records and their byte-for-byte history copies
                // are validated by the legacy acceptance loader.
                validate_legacy_ledger_path(workspace, &path, &fields, &raw)?;
                legacy_records.push((
                    required_scalar(&fields, "conflict_id")?,
                    required_scalar(&fields, "evidence_hash")?,
                ));
            }
        }
    }
    validate_ledger_links(&batches, &items, &histories)?;
    let mut approval_references = BTreeSet::new();
    for history in histories
        .iter()
        .filter(|history| history.event == "human-decided")
    {
        let Some(approval_id) = history.approval_id.as_ref() else {
            continue;
        };
        let action = history
            .approval_action
            .clone()
            .ok_or_else(|| eyre!("anchored human history is missing its approval action"))?;
        let digest = parse_sha256_digest(
            history
                .approval_subject_digest
                .as_deref()
                .ok_or_else(|| eyre!("anchored human history is missing its subject digest"))?,
            "human approval subject digest",
        )?;
        approval_references.insert(LedgerApprovalReference {
            approval_id: approval_id.clone(),
            purpose: LedgerApprovalPurpose::HumanDecision,
            batch_id: history.batch_id.clone(),
            approval_action: action,
            approval_subject_digest: digest,
            issued_at: parse_i64(&history.occurred_at)?,
        });
    }
    for batch in batches.values() {
        let Some(approval_id) = batch.final_approval_id.as_ref() else {
            continue;
        };
        let digest = parse_sha256_digest(
            batch
                .final_approval_subject_digest
                .as_deref()
                .ok_or_else(|| {
                    eyre!("anchored applied batch is missing its approval subject digest")
                })?,
            "apply approval subject digest",
        )?;
        approval_references.insert(LedgerApprovalReference {
            approval_id: approval_id.clone(),
            purpose: LedgerApprovalPurpose::BatchApply,
            batch_id: batch.id.clone(),
            approval_action: "apply".to_string(),
            approval_subject_digest: digest,
            issued_at: parse_i64(
                batch
                    .applied_at
                    .as_deref()
                    .ok_or_else(|| eyre!("applied batch is missing its timestamp"))?,
            )?,
        });
    }
    expected.approval_references = approval_references.into_iter().collect();
    expected.applied_v2_batch_ids = batches
        .values()
        .filter(|batch| {
            batch.ledger_version == LEGACY_LEDGER_VERSION && batch.state == BatchState::Applied
        })
        .map(|batch| batch.id.clone())
        .collect();
    expected.applied_v2_batch_ids.sort();
    expected.applied_batch_ids = batches
        .values()
        .filter(|batch| batch.state == BatchState::Applied)
        .map(|batch| batch.id.clone())
        .collect();
    expected.unbound_legacy_records = legacy_records
        .iter()
        .filter(|(conflict_id, evidence_hash)| {
            !items.values().any(|item| {
                item.conflict_id == *conflict_id
                    && item.evidence_hash == *evidence_hash
                    && item.decision == Some(ConflictDecision::KeepBoth)
                    && batches
                        .get(&item.batch_id)
                        .is_some_and(|batch| batch.state == BatchState::Applied)
            })
        })
        .count();
    for item in items.values() {
        expected.memory_ids.extend(item.memory_ids.iter().cloned());
        if !batches
            .get(&item.batch_id)
            .is_some_and(|batch| batch.state == BatchState::Applied)
        {
            continue;
        }
        merge_body_reference_map(&mut expected.body_hashes, item.body_refs.clone())?;
        merge_reference_map(
            &mut expected.provenance_hashes,
            item.provenance_refs.clone(),
            "provenance",
            "provenance",
        )?;
        merge_reference_map(
            &mut expected.fact_hashes,
            item.fact_refs.clone(),
            "fact",
            "claim",
        )?;
    }
    for history in histories
        .iter()
        .filter(|history| history.event == "applied")
    {
        merge_body_reference_map(&mut expected.body_hashes, history.body_refs.clone())?;
    }
    for memory_id in expected
        .body_hashes
        .keys()
        .chain(expected.provenance_hashes.keys())
    {
        expected.memory_ids.insert(memory_id.clone());
    }
    Ok(expected)
}

pub fn referenced_approval_ids(workspace: &Workspace) -> Result<Vec<LedgerApprovalReference>> {
    Ok(load_reference_expectations(workspace)?.approval_references)
}

pub fn expected_approval_links(workspace: &Workspace) -> Result<Vec<LedgerProofLink>> {
    referenced_approval_ids(workspace)?
        .into_iter()
        .map(|reference| {
            let kind = match reference.approval_action.as_str() {
                "batch-review" => ProofKind::ConflictReview,
                "accept" => ProofKind::ConflictAccept,
                "resolve" => ProofKind::ConflictResolve,
                "apply" => ProofKind::ConflictApply,
                action => {
                    return Err(eyre!(
                        "conflict ledger references unsupported approval action {action:?}"
                    ));
                }
            };
            Ok(LedgerProofLink {
                proof_id: reference.approval_id,
                kind,
                subject_id: reference.batch_id,
                subject_digest: reference.approval_subject_digest,
                issued_at: reference.issued_at,
            })
        })
        .collect()
}

pub fn applied_v2_batch_ids(workspace: &Workspace) -> Result<Vec<String>> {
    Ok(load_reference_expectations(workspace)?.applied_v2_batch_ids)
}

fn ensure_approval_id_unused(workspace: &Workspace, approval_id: &str) -> Result<()> {
    if load_reference_expectations(workspace)?
        .approval_references
        .iter()
        .any(|reference| reference.approval_id == approval_id)
    {
        return Err(eyre!(
            "approval id {approval_id} is already referenced by the conflict ledger"
        ));
    }
    Ok(())
}

fn parse_history_record(
    workspace: &Workspace,
    path: &Path,
    raw: &str,
    fields: &frontmatter::Frontmatter,
) -> Result<StructuredHistory> {
    let ledger_version = parse_ledger_version(fields)?;
    let event = required_scalar(fields, "event")?;
    if !matches!(
        event.as_str(),
        "created" | "recommended" | "human-decided" | "applied"
    ) {
        return Err(eyre!("unknown conflict history event {event:?}"));
    }
    let mut allowed = vec![
        "record_type",
        "version",
        "event",
        "batch_id",
        "conflict_id",
        "evidence_hash",
        "risk",
        "recommended_risk",
        "memory_ids",
        "body_refs",
        "provenance_refs",
        "fact_refs",
        "decision",
        "keep",
        "effective_at",
        "actor",
        "reason",
        "occurred_at",
        "review_digest",
        "recommendation_revision",
        "human_revision",
    ];
    if ledger_version == CURRENT_LEDGER_VERSION
        && matches!(event.as_str(), "human-decided" | "applied")
    {
        allowed.push("approval_id");
        allowed.push("approval_action");
        allowed.push("approval_subject_digest");
        require_field(fields, "approval_id")?;
        require_field(fields, "approval_action")?;
        require_field(fields, "approval_subject_digest")?;
    }
    validate_fields(fields, &allowed)?;
    require_value(fields, "record_type", "conflict-history")?;
    let batch_id = required_scalar(fields, "batch_id")?;
    validate_id(&batch_id, "batch")?;
    let conflict_id = required_scalar(fields, "conflict_id")?;
    validate_id(&conflict_id, "conflict")?;
    let evidence_hash = required_scalar(fields, "evidence_hash")?;
    validate_id(&evidence_hash, "evidence")?;
    let risk = Risk::from_str(&required_scalar(fields, "risk")?)?;
    let recommended_risk = frontmatter::get_optional_scalar(fields, "recommended_risk")?
        .as_deref()
        .map(Risk::from_str)
        .transpose()?;
    if risk == Risk::Critical
        && recommended_risk.is_some_and(|recommended| recommended != Risk::Critical)
    {
        return Err(eyre!(
            "conflict history cannot de-escalate intrinsic critical risk"
        ));
    }
    let event_id = semantic::strong_id("event", raw);
    let expected_path = history_dir(workspace)
        .join(&conflict_id)
        .join(format!("{event_id}.md"));
    if path != expected_path {
        return Err(eyre!(
            "conflict history {} does not match its content-addressed path {}",
            path.display(),
            expected_path.display()
        ));
    }
    let memory_ids = frontmatter::get_list(fields, "memory_ids");
    if memory_ids.is_empty() {
        return Err(eyre!("conflict history must retain its source memory ids"));
    }
    validate_unique_strings(&memory_ids, "memory_ids")?;
    let body_refs = frontmatter::get_list(fields, "body_refs");
    let mut body = BTreeMap::<String, BTreeSet<String>>::new();
    merge_body_reference_map(&mut body, body_refs.clone())?;
    let provenance_refs = frontmatter::get_list(fields, "provenance_refs");
    let mut provenance = BTreeMap::new();
    merge_reference_map(
        &mut provenance,
        provenance_refs.clone(),
        "provenance",
        "provenance",
    )?;
    let fact_refs = frontmatter::get_list(fields, "fact_refs");
    let mut facts = BTreeMap::new();
    merge_reference_map(&mut facts, fact_refs.clone(), "fact", "claim")?;
    if memory_ids.len() < 2 && facts.len() < 2 {
        return Err(eyre!(
            "conflict history must retain at least two memory or fact sources"
        ));
    }
    let memory_id_set = memory_ids.iter().cloned().collect::<BTreeSet<_>>();
    if body.keys().cloned().collect::<BTreeSet<_>>() != memory_id_set
        || provenance.keys().cloned().collect::<BTreeSet<_>>() != memory_id_set
        || body_refs.len() != memory_ids.len()
        || provenance_refs.len() != memory_ids.len()
        || body.values().any(|hashes| hashes.len() != 1)
        || fact_refs.len() != facts.len()
    {
        return Err(eyre!(
            "conflict history must bind exactly one body and provenance for every source memory"
        ));
    }
    let decision = frontmatter::get_optional_scalar(fields, "decision")?
        .as_deref()
        .map(ConflictDecision::from_str)
        .transpose()?;
    let effective_at = frontmatter::get_optional_scalar(fields, "effective_at")?;
    if let Some(at) = effective_at.as_deref() {
        parse_i64(at)?;
    }
    let actor = frontmatter::get_optional_scalar(fields, "actor")?;
    if let Some(actor) = actor.as_deref() {
        validate_actor(actor, "history actor")?;
    }
    let approval_id = if ledger_version == CURRENT_LEDGER_VERSION
        && matches!(event.as_str(), "human-decided" | "applied")
    {
        Some(required_scalar(fields, "approval_id")?)
    } else {
        None
    };
    if let Some(approval_id) = approval_id.as_deref() {
        validate_approval_id(approval_id)?;
    }
    let approval_action = if ledger_version == CURRENT_LEDGER_VERSION
        && matches!(event.as_str(), "human-decided" | "applied")
    {
        Some(required_scalar(fields, "approval_action")?)
    } else {
        None
    };
    if let Some(action) = approval_action.as_deref() {
        if event == "applied" {
            if action != "apply" {
                return Err(eyre!("applied approval action must be \"apply\""));
            }
        } else {
            validate_review_approval_action(action)?;
        }
    }
    let approval_subject_digest = if ledger_version == CURRENT_LEDGER_VERSION
        && matches!(event.as_str(), "human-decided" | "applied")
    {
        Some(required_scalar(fields, "approval_subject_digest")?)
    } else {
        None
    };
    if let Some(digest) = approval_subject_digest.as_deref() {
        parse_sha256_digest(digest, "history approval subject digest")?;
    }
    let reason = frontmatter::get_optional_scalar(fields, "reason")?;
    validate_optional_reason(reason.as_deref(), "history reason")?;
    let occurred_at = required_time(fields, "occurred_at")?;
    let review_digest = frontmatter::get_optional_scalar(fields, "review_digest")?;
    if let Some(digest) = review_digest.as_deref() {
        validate_id(digest, "review")?;
    }
    let recommendation_revision =
        frontmatter::get_optional_scalar(fields, "recommendation_revision")?
            .as_deref()
            .map(str::parse::<u64>)
            .transpose()
            .map_err(|_| eyre!("recommendation_revision must be an unsigned integer"))?;
    let human_revision = frontmatter::get_optional_scalar(fields, "human_revision")?
        .as_deref()
        .map(str::parse::<u64>)
        .transpose()
        .map_err(|_| eyre!("human_revision must be an unsigned integer"))?;
    Ok(StructuredHistory {
        ledger_version,
        event,
        batch_id,
        conflict_id,
        evidence_hash,
        risk,
        recommended_risk,
        memory_ids,
        body_refs,
        provenance_refs,
        fact_refs,
        decision,
        keep: frontmatter::get_optional_scalar(fields, "keep")?,
        effective_at,
        actor,
        approval_id,
        approval_action,
        approval_subject_digest,
        reason,
        occurred_at,
        review_digest,
        recommendation_revision,
        human_revision,
    })
}

fn validate_ledger_links(
    batches: &BTreeMap<String, ConflictBatch>,
    items: &BTreeMap<(String, String), ConflictBatchItem>,
    histories: &[StructuredHistory],
) -> Result<()> {
    for ((batch_id, conflict_id), item) in items {
        let batch = batches.get(batch_id).ok_or_else(|| {
            eyre!("conflict batch item {conflict_id} references missing batch {batch_id}")
        })?;
        if !batch.conflict_ids.contains(conflict_id) {
            return Err(eyre!(
                "conflict batch item {conflict_id} is not declared by batch {batch_id}"
            ));
        }
        if item.batch_id != *batch_id || item.conflict_id != *conflict_id {
            return Err(eyre!("conflict batch item key does not match its contents"));
        }
        if batch.ledger_version == LEGACY_LEDGER_VERSION
            && item.ledger_version != LEGACY_LEDGER_VERSION
        {
            return Err(eyre!(
                "legacy conflict batch {batch_id} cannot contain a newer item schema"
            ));
        }
    }

    for batch in batches.values() {
        let declared = batch.conflict_ids.iter().cloned().collect::<BTreeSet<_>>();
        let present = items
            .keys()
            .filter(|(batch_id, _)| batch_id == &batch.id)
            .map(|(_, conflict_id)| conflict_id.clone())
            .collect::<BTreeSet<_>>();
        if declared != present {
            return Err(eyre!(
                "conflict batch {} item set does not match its manifest",
                batch.id
            ));
        }
        if batch.state == BatchState::Applied {
            let ordered_items = batch
                .conflict_ids
                .iter()
                .map(|conflict_id| {
                    items
                        .get(&(batch.id.clone(), conflict_id.clone()))
                        .ok_or_else(|| {
                            eyre!("conflict batch {} is missing item {conflict_id}", batch.id)
                        })
                })
                .collect::<Result<Vec<_>>>()?;
            if ordered_items.iter().any(|item| item.decision.is_none()) {
                return Err(eyre!(
                    "applied conflict batch {} contains an unreviewed item",
                    batch.id
                ));
            }
            match batch.ledger_version {
                LEGACY_LEDGER_VERSION
                    if ordered_items
                        .iter()
                        .all(|item| item.ledger_version == LEGACY_LEDGER_VERSION) => {}
                CURRENT_LEDGER_VERSION
                    if batch.final_approval_id.is_some()
                        && batch.final_approval_subject_digest.is_some()
                        && ordered_items.iter().all(|item| {
                            item.ledger_version == CURRENT_LEDGER_VERSION
                                && item.human_approval_id.is_some()
                                && item.human_approval_action.is_some()
                                && item.human_approval_subject_digest.is_some()
                        }) => {}
                LEGACY_LEDGER_VERSION => {
                    return Err(eyre!(
                        "applied legacy conflict batch {} contains a non-legacy item",
                        batch.id
                    ));
                }
                CURRENT_LEDGER_VERSION => {
                    return Err(eyre!(
                        "applied conflict batch {} contains an unanchored decision",
                        batch.id
                    ));
                }
                _ => unreachable!("ledger versions are checked while parsing"),
            }
            let mut digest_items = ordered_items;
            digest_items.sort_by(|left, right| left.conflict_id.cmp(&right.conflict_id));
            let digest = review_digest_items(batch, &digest_items);
            if batch.approved_digest.as_deref() != Some(digest.as_str()) {
                return Err(eyre!(
                    "applied conflict batch {} review digest does not match its frozen decisions",
                    batch.id
                ));
            }
            if batch.ledger_version == CURRENT_LEDGER_VERSION {
                let approver = batch.final_approved_by.as_deref().ok_or_else(|| {
                    eyre!(
                        "applied conflict batch {} is missing its approver",
                        batch.id
                    )
                })?;
                let stored_subject = parse_sha256_digest(
                    batch
                        .final_approval_subject_digest
                        .as_deref()
                        .ok_or_else(|| {
                            eyre!(
                                "applied conflict batch {} is missing its approval subject digest",
                                batch.id
                            )
                        })?,
                    "apply approval subject digest",
                )?;
                let apply_items = digest_items
                    .iter()
                    .map(|item| {
                        Ok((
                            item.conflict_id.clone(),
                            item.human_approval_id.clone().ok_or_else(|| {
                                eyre!(
                                    "applied conflict {} is missing its human approval id",
                                    item.conflict_id
                                )
                            })?,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let recomputed_subject =
                    apply_subject_digest_from_parts(&batch.id, &digest, approver, apply_items)?;
                if recomputed_subject != stored_subject {
                    return Err(eyre!(
                        "applied conflict batch {} approval subject does not match its exact frozen review",
                        batch.id
                    ));
                }
            }
        }

        for conflict_id in &batch.conflict_ids {
            let item = items
                .get(&(batch.id.clone(), conflict_id.clone()))
                .ok_or_else(|| {
                    eyre!("conflict batch {} is missing item {conflict_id}", batch.id)
                })?;
            let related = histories
                .iter()
                .filter(|history| {
                    history.batch_id == batch.id && history.conflict_id == *conflict_id
                })
                .collect::<Vec<_>>();
            for history in &related {
                if !history_matches_item(history, item, history.event != "applied") {
                    return Err(eyre!(
                        "conflict history {conflict_id} does not match its frozen batch evidence"
                    ));
                }
            }

            let created = related
                .iter()
                .filter(|history| history.event == "created")
                .copied()
                .collect::<Vec<_>>();
            if created.len() != 1
                || !created.iter().all(|history| {
                    history.actor.as_deref() == Some("rem")
                        && history.recommended_risk.is_none()
                        && history.decision.is_none()
                        && history.keep.is_none()
                        && history.effective_at.is_none()
                        && history.reason.is_none()
                        && history.approval_id.is_none()
                        && history.approval_action.is_none()
                        && history.approval_subject_digest.is_none()
                        && history.review_digest.is_none()
                        && history.recommendation_revision.is_none()
                        && history.human_revision.is_none()
                        && history.occurred_at == batch.created_at
                        && (batch.ledger_version == CURRENT_LEDGER_VERSION
                            || history.ledger_version == LEGACY_LEDGER_VERSION)
                })
            {
                return Err(eyre!(
                    "conflict batch item {conflict_id} must have exactly one matching created history"
                ));
            }

            let recommendations = related
                .iter()
                .filter(|history| history.event == "recommended")
                .copied()
                .collect::<Vec<_>>();
            validate_revision_sequence(
                "recommendation",
                conflict_id,
                item.recommendation_revision,
                recommendations
                    .iter()
                    .map(|history| history.recommendation_revision)
                    .collect(),
            )?;
            if recommendations.iter().any(|history| {
                history.human_revision.is_some()
                    || history.approval_id.is_some()
                    || history.approval_action.is_some()
                    || history.approval_subject_digest.is_some()
                    || history.decision.is_none()
                    || history.actor.is_none()
                    || history.review_digest.is_some()
            }) {
                return Err(eyre!(
                    "conflict batch item {conflict_id} has malformed recommendation history"
                ));
            }
            if item.recommendation_revision > 0 {
                let latest = recommendations
                    .iter()
                    .find(|history| {
                        history.recommendation_revision == Some(item.recommendation_revision)
                    })
                    .copied()
                    .ok_or_else(|| {
                        eyre!(
                            "conflict batch item {conflict_id} is missing its latest recommendation"
                        )
                    })?;
                if latest.recommended_risk != item.recommended_risk
                    || latest.decision != item.recommended_decision
                    || latest.keep != item.recommended_keep
                    || latest.effective_at != item.recommended_at
                    || latest.actor != item.recommended_by
                    || latest.reason != item.recommendation_reason
                    || Some(latest.occurred_at.as_str()) != item.recommendation_at.as_deref()
                {
                    return Err(eyre!(
                        "conflict batch item {conflict_id} does not match its latest recommendation history"
                    ));
                }
            }

            let human_decisions = related
                .iter()
                .filter(|history| history.event == "human-decided")
                .copied()
                .collect::<Vec<_>>();
            validate_revision_sequence(
                "human decision",
                conflict_id,
                item.human_revision,
                human_decisions
                    .iter()
                    .map(|history| history.human_revision)
                    .collect(),
            )?;
            if human_decisions.iter().any(|history| {
                history.recommendation_revision
                    != (item.recommendation_revision > 0).then_some(item.recommendation_revision)
                    || history.recommended_risk != item.recommended_risk
                    || history.decision.is_none()
                    || history.actor.is_none()
                    || history.review_digest.is_some()
            }) {
                return Err(eyre!(
                    "conflict batch item {conflict_id} has malformed human-decision history"
                ));
            }
            if item.human_revision > 0 {
                let latest = human_decisions
                    .iter()
                    .find(|history| history.human_revision == Some(item.human_revision))
                    .copied()
                    .ok_or_else(|| {
                        eyre!(
                            "conflict batch item {conflict_id} is missing its latest human decision"
                        )
                    })?;
                if latest.decision != item.decision
                    || latest.keep != item.keep
                    || latest.effective_at != item.effective_at
                    || latest.actor != item.human_decided_by
                    || latest.approval_id != item.human_approval_id
                    || latest.approval_action != item.human_approval_action
                    || latest.approval_subject_digest != item.human_approval_subject_digest
                    || latest.reason != item.human_reason
                    || Some(latest.occurred_at.as_str()) != item.human_decided_at.as_deref()
                {
                    return Err(eyre!(
                        "conflict batch item {conflict_id} does not match its latest human-decision history"
                    ));
                }
            }

            let applied = related
                .iter()
                .filter(|history| history.event == "applied")
                .copied()
                .collect::<Vec<_>>();
            let expected_applied = usize::from(batch.state == BatchState::Applied);
            if applied.len() != expected_applied {
                return Err(eyre!(
                    "conflict batch item {conflict_id} must have {expected_applied} applied history records"
                ));
            }
            if let Some(history) = applied.first() {
                let digest = batch.approved_digest.as_deref().unwrap_or_default();
                if history.recommended_risk != item.recommended_risk
                    || history.recommendation_revision
                        != (item.recommendation_revision > 0)
                            .then_some(item.recommendation_revision)
                    || history.human_revision != Some(item.human_revision)
                    || history.decision != item.decision
                    || history.keep != item.keep
                    || history.effective_at != item.effective_at
                    || history.actor != batch.final_approved_by
                    || history.approval_id != batch.final_approval_id
                    || history.approval_action.as_deref()
                        != batch.final_approval_id.as_ref().map(|_| "apply")
                    || history.approval_subject_digest != batch.final_approval_subject_digest
                    || history.reason != item.human_reason
                    || history.review_digest.as_deref() != Some(digest)
                    || Some(history.occurred_at.as_str()) != batch.applied_at.as_deref()
                    || (batch.ledger_version == LEGACY_LEDGER_VERSION
                        && history.ledger_version != LEGACY_LEDGER_VERSION)
                    || (batch.ledger_version == CURRENT_LEDGER_VERSION
                        && history.ledger_version != CURRENT_LEDGER_VERSION)
                {
                    return Err(eyre!(
                        "applied conflict batch item {conflict_id} has inconsistent applied history"
                    ));
                }
            }
        }
    }

    for history in histories {
        let item = items
            .get(&(history.batch_id.clone(), history.conflict_id.clone()))
            .ok_or_else(|| {
                eyre!(
                    "conflict history for {} references missing batch item {}",
                    history.conflict_id,
                    history.batch_id
                )
            })?;
        if !history_matches_item(history, item, history.event != "applied") {
            return Err(eyre!(
                "conflict history {} does not match its frozen batch evidence",
                history.conflict_id
            ));
        }
    }
    validate_approval_reuse(histories)?;
    validate_review_approval_subjects(batches, items, histories)?;
    Ok(())
}

fn validate_approval_reuse(histories: &[StructuredHistory]) -> Result<()> {
    let mut uses = BTreeMap::<
        String,
        (
            LedgerApprovalPurpose,
            String,
            String,
            String,
            String,
            BTreeSet<String>,
        ),
    >::new();
    for history in histories {
        let Some(approval_id) = history.approval_id.as_ref() else {
            continue;
        };
        let purpose = match history.event.as_str() {
            "human-decided" => LedgerApprovalPurpose::HumanDecision,
            "applied" => LedgerApprovalPurpose::BatchApply,
            _ => {
                return Err(eyre!(
                    "approval id {approval_id} is attached to an unsupported history event"
                ));
            }
        };
        let action = history
            .approval_action
            .as_ref()
            .ok_or_else(|| eyre!("anchored history is missing its approval action"))?;
        let subject_digest = history
            .approval_subject_digest
            .as_ref()
            .ok_or_else(|| eyre!("anchored history is missing its approval subject digest"))?;
        let entry = uses.entry(approval_id.clone()).or_insert_with(|| {
            (
                purpose,
                history.batch_id.clone(),
                history.occurred_at.clone(),
                action.clone(),
                subject_digest.clone(),
                BTreeSet::new(),
            )
        });
        if entry.0 != purpose
            || entry.1 != history.batch_id
            || entry.2 != history.occurred_at
            || entry.3 != *action
            || entry.4 != *subject_digest
        {
            return Err(eyre!(
                "approval id {approval_id} is reused across distinct conflict ledger operations"
            ));
        }
        if !entry.5.insert(history.conflict_id.clone()) {
            return Err(eyre!(
                "approval id {approval_id} is reused for multiple revisions of conflict {}",
                history.conflict_id
            ));
        }
    }
    Ok(())
}

fn validate_review_approval_subjects(
    batches: &BTreeMap<String, ConflictBatch>,
    items: &BTreeMap<(String, String), ConflictBatchItem>,
    histories: &[StructuredHistory],
) -> Result<()> {
    let mut groups = BTreeMap::<String, Vec<&StructuredHistory>>::new();
    for history in histories
        .iter()
        .filter(|history| history.event == "human-decided")
    {
        if let Some(approval_id) = history.approval_id.as_ref() {
            groups.entry(approval_id.clone()).or_default().push(history);
        }
    }

    for (approval_id, group) in groups {
        let first = group
            .first()
            .copied()
            .ok_or_else(|| eyre!("approval {approval_id} has no human decisions"))?;
        let action = first
            .approval_action
            .as_deref()
            .ok_or_else(|| eyre!("approval {approval_id} is missing its action"))?;
        let claimed_actor = first
            .actor
            .as_deref()
            .ok_or_else(|| eyre!("approval {approval_id} is missing its claimed actor"))?;
        let occurred_at = first.occurred_at.as_str();
        let encoded_digest = first
            .approval_subject_digest
            .as_deref()
            .ok_or_else(|| eyre!("approval {approval_id} is missing its subject digest"))?;
        let expected_digest = parse_sha256_digest(encoded_digest, "human approval subject digest")?;
        if group.iter().any(|history| {
            history.batch_id != first.batch_id
                || history.approval_action.as_deref() != Some(action)
                || history.actor.as_deref() != Some(claimed_actor)
                || history.occurred_at != occurred_at
                || history.approval_subject_digest.as_deref() != Some(encoded_digest)
        }) {
            return Err(eyre!(
                "approval id {approval_id} is reused across distinct human-decision subjects"
            ));
        }
        let batch = batches.get(&first.batch_id).ok_or_else(|| {
            eyre!(
                "approval {approval_id} references missing batch {}",
                first.batch_id
            )
        })?;
        let mut subject_items = Vec::with_capacity(group.len());
        for history in group {
            let item = items
                .get(&(history.batch_id.clone(), history.conflict_id.clone()))
                .ok_or_else(|| {
                    eyre!(
                        "approval {approval_id} references missing conflict item {}",
                        history.conflict_id
                    )
                })?;
            subject_items.push(review_subject_item_from_history(item, history, histories)?);
        }
        let actual_digest =
            review_subject_digest_from_items(&batch.id, action, claimed_actor, subject_items)?;
        if actual_digest != expected_digest {
            return Err(eyre!(
                "approval {approval_id} subject digest does not match its exact human-decision history set"
            ));
        }
    }
    Ok(())
}

fn review_subject_item_from_history(
    item: &ConflictBatchItem,
    history: &StructuredHistory,
    histories: &[StructuredHistory],
) -> Result<ReviewApprovalSubjectItem> {
    if history.event != "human-decided" {
        return Err(eyre!("approval subject history must be human-decided"));
    }
    let result_human_revision = history
        .human_revision
        .ok_or_else(|| eyre!("anchored human history is missing its revision"))?;
    let current_human_revision = result_human_revision
        .checked_sub(1)
        .ok_or_else(|| eyre!("anchored human history has revision zero"))?;
    let recommendation_revision = history.recommendation_revision.unwrap_or(0);

    let recommendation = if recommendation_revision == 0 {
        None
    } else {
        Some(
            histories
                .iter()
                .find(|candidate| {
                    candidate.event == "recommended"
                        && candidate.batch_id == history.batch_id
                        && candidate.conflict_id == history.conflict_id
                        && candidate.recommendation_revision == Some(recommendation_revision)
                })
                .ok_or_else(|| {
                    eyre!(
                        "anchored human history for {} is missing recommendation revision {recommendation_revision}",
                        history.conflict_id
                    )
                })?,
        )
    };
    let previous_human = if current_human_revision == 0 {
        None
    } else {
        Some(
            histories
                .iter()
                .find(|candidate| {
                    candidate.event == "human-decided"
                        && candidate.batch_id == history.batch_id
                        && candidate.conflict_id == history.conflict_id
                        && candidate.human_revision == Some(current_human_revision)
                })
                .ok_or_else(|| {
                    eyre!(
                        "anchored human history for {} is missing prior human revision {current_human_revision}",
                        history.conflict_id
                    )
                })?,
        )
    };

    let decision = history
        .decision
        .ok_or_else(|| eyre!("anchored human history is missing its decision"))?;
    validate_optional_reason(history.reason.as_deref(), "human reason")?;
    let (keep, effective_at) = validate_choice(
        item,
        decision,
        history.keep.as_deref(),
        history.effective_at.as_deref().map(parse_i64).transpose()?,
    )?;

    Ok(ReviewApprovalSubjectItem {
        conflict_id: history.conflict_id.clone(),
        evidence_hash: history.evidence_hash.clone(),
        kind: item.kind,
        risk: history.risk,
        recommended_risk: history.recommended_risk,
        memory_ids: history.memory_ids.clone(),
        body_refs: history.body_refs.clone(),
        provenance_refs: history.provenance_refs.clone(),
        fact_refs: history.fact_refs.clone(),
        recommended_decision: recommendation.and_then(|entry| entry.decision),
        recommended_keep: recommendation.and_then(|entry| entry.keep.clone()),
        recommended_at: recommendation.and_then(|entry| entry.effective_at.clone()),
        recommendation_reason: recommendation.and_then(|entry| entry.reason.clone()),
        recommended_by: recommendation.and_then(|entry| entry.actor.clone()),
        recommendation_at: recommendation.map(|entry| entry.occurred_at.clone()),
        recommendation_revision,
        current_decision: previous_human.and_then(|entry| entry.decision),
        current_keep: previous_human.and_then(|entry| entry.keep.clone()),
        current_effective_at: previous_human.and_then(|entry| entry.effective_at.clone()),
        current_human_reason: previous_human.and_then(|entry| entry.reason.clone()),
        current_claimed_actor: previous_human.and_then(|entry| entry.actor.clone()),
        current_human_decided_at: previous_human.map(|entry| entry.occurred_at.clone()),
        current_human_approval_id: previous_human.and_then(|entry| entry.approval_id.clone()),
        current_human_approval_action: previous_human
            .and_then(|entry| entry.approval_action.clone()),
        current_human_approval_subject_digest: previous_human
            .and_then(|entry| entry.approval_subject_digest.clone()),
        current_human_revision,
        decision,
        keep,
        effective_at: effective_at.map(|value| value.to_string()),
        human_reason: history.reason.clone(),
    })
}

fn validate_revision_sequence(
    label: &str,
    conflict_id: &str,
    expected_latest: u64,
    mut revisions: Vec<Option<u64>>,
) -> Result<()> {
    let expected_count = usize::try_from(expected_latest)
        .map_err(|_| eyre!("{label} revision is too large for conflict {conflict_id}"))?;
    if revisions.len() != expected_count || revisions.iter().any(Option::is_none) {
        return Err(eyre!(
            "conflict {conflict_id} must retain exactly {expected_count} {label} history revisions"
        ));
    }
    revisions.sort_unstable();
    for (index, revision) in revisions.into_iter().enumerate() {
        let expected = u64::try_from(index + 1)
            .map_err(|_| eyre!("{label} revision overflow for conflict {conflict_id}"))?;
        if revision != Some(expected) {
            return Err(eyre!(
                "conflict {conflict_id} {label} history revisions must be contiguous from 1"
            ));
        }
    }
    Ok(())
}

fn history_matches_item(
    history: &StructuredHistory,
    item: &ConflictBatchItem,
    require_original_body: bool,
) -> bool {
    history.evidence_hash == item.evidence_hash
        && history.risk == item.risk
        && history.memory_ids == item.memory_ids
        && (!require_original_body || history.body_refs == item.body_refs)
        && history.provenance_refs == item.provenance_refs
        && history.fact_refs == item.fact_refs
}

fn validate_legacy_ledger_path(
    workspace: &Workspace,
    path: &Path,
    fields: &frontmatter::Frontmatter,
    raw: &str,
) -> Result<()> {
    validate_fields(
        fields,
        &[
            "conflict_id",
            "decision",
            "evidence_hash",
            "accepted_at",
            "reason",
        ],
    )?;
    let conflict_id = required_scalar(fields, "conflict_id")?;
    validate_id(&conflict_id, "conflict")?;
    require_value(fields, "decision", "keep-both")?;
    validate_id(&required_scalar(fields, "evidence_hash")?, "evidence")?;
    required_time(fields, "accepted_at")?;
    validate_optional_reason(
        frontmatter::get_optional_scalar(fields, "reason")?.as_deref(),
        "legacy decision reason",
    )?;

    let top_level = workspace.conflicts_dir().join(format!("{conflict_id}.md"));
    let event_id = semantic::strong_id("event", &format!("legacy\n{conflict_id}\n{raw}"));
    let archived = history_dir(workspace)
        .join(&conflict_id)
        .join(format!("{event_id}.md"));
    if path != top_level && path != archived {
        return Err(eyre!(
            "legacy conflict decision {} is stored outside its canonical path",
            path.display()
        ));
    }
    Ok(())
}

fn merge_reference_map(
    target: &mut BTreeMap<String, String>,
    entries: Vec<String>,
    label: &str,
    hash_prefix: &str,
) -> Result<()> {
    for entry in entries {
        let (id, hash) = entry
            .split_once('=')
            .ok_or_else(|| eyre!("invalid {label} ledger reference {entry:?}"))?;
        validate_id(hash, hash_prefix)?;
        if let Some(existing) = target.insert(id.to_string(), hash.to_string())
            && existing != hash
        {
            return Err(eyre!("conflicting {label} ledger hashes for source {id}"));
        }
    }
    Ok(())
}

fn merge_body_reference_map(
    target: &mut BTreeMap<String, BTreeSet<String>>,
    entries: Vec<String>,
) -> Result<()> {
    for entry in entries {
        let (id, hash) = entry
            .split_once('=')
            .ok_or_else(|| eyre!("invalid body ledger reference {entry:?}"))?;
        validate_id(hash, "body")?;
        target
            .entry(id.to_string())
            .or_default()
            .insert(hash.to_string());
    }
    Ok(())
}

fn validate_history_append_only(workspace: &Workspace) -> Result<()> {
    validate_history_append_only_at(workspace, workspace.root(), None)
}

fn validate_history_append_only_at(
    content_workspace: &Workspace,
    git_root: &Path,
    head: Option<&str>,
) -> Result<()> {
    let mut command = git_command::in_repository(git_root);
    command.arg("rev-list");
    if let Some(head) = head {
        command.arg(head);
    } else {
        command.arg("--all");
    }
    let revisions = command.output()?;
    if !revisions.status.success() {
        return Err(eyre!(
            "failed to enumerate Git history for conflict ledger validation"
        ));
    }
    let revisions =
        String::from_utf8(revisions.stdout).wrap_err("Git revision output is not valid UTF-8")?;
    let mut historical = BTreeMap::<String, Vec<u8>>::new();
    for revision in revisions.lines().filter(|revision| !revision.is_empty()) {
        let listed = git_command::in_repository(git_root)
            .args([
                "ls-tree",
                "-r",
                "-z",
                "--name-only",
                revision,
                "--",
                "conflicts/history",
            ])
            .output()?;
        if !listed.status.success() {
            return Err(eyre!(
                "failed to inspect conflict history tree at revision {revision}"
            ));
        }
        for raw_path in listed.stdout.split(|byte| *byte == 0) {
            if raw_path.is_empty() {
                continue;
            }
            let relative = std::str::from_utf8(raw_path)
                .wrap_err("tracked conflict history path is not valid UTF-8")?;
            let relative_path = Path::new(relative);
            if !relative.starts_with("conflicts/history/")
                || !relative.ends_with(".md")
                || relative_path.is_absolute()
                || relative_path
                    .components()
                    .any(|component| !matches!(component, std::path::Component::Normal(_)))
            {
                return Err(eyre!(
                    "tracked conflict history path {relative:?} is invalid"
                ));
            }
            let shown = git_command::in_repository(git_root)
                .args(["show", &format!("{revision}:{relative}")])
                .output()?;
            if !shown.status.success() {
                return Err(eyre!(
                    "failed to read tracked conflict history {relative} at {revision}"
                ));
            }
            if let Some(existing) = historical.insert(relative.to_string(), shown.stdout.clone())
                && existing != shown.stdout
            {
                return Err(eyre!(
                    "tracked conflict history {relative} was modified in reachable Git history"
                ));
            }
        }
    }

    for (relative, historical_bytes) in historical {
        let path = content_workspace.root().join(&relative);
        let working = match transaction::transaction_path_entry(&path)? {
            transaction::TransactionPathEntry::Live => fs::read(&path).wrap_err_with(|| {
                format!("tracked conflict history {relative} cannot be removed or replaced")
            })?,
            transaction::TransactionPathEntry::Regular { bytes, .. } => bytes,
            transaction::TransactionPathEntry::Absent
            | transaction::TransactionPathEntry::Symlink { .. }
            | transaction::TransactionPathEntry::Directory => {
                return Err(eyre!(
                    "tracked conflict history {relative} cannot be removed or replaced"
                ));
            }
        };
        if working != historical_bytes {
            return Err(eyre!(
                "tracked conflict history {relative} is append-only and cannot be modified"
            ));
        }
    }
    Ok(())
}

fn validate_frozen_references(
    memory_ids: &[String],
    fact_ids: &[String],
    body_refs: &[String],
    provenance_refs: &[String],
    fact_refs: &[String],
    label: &str,
) -> Result<()> {
    let memory_ids = memory_ids.iter().cloned().collect::<BTreeSet<_>>();
    let fact_ids = fact_ids.iter().cloned().collect::<BTreeSet<_>>();
    let mut bodies = BTreeMap::<String, BTreeSet<String>>::new();
    merge_body_reference_map(&mut bodies, body_refs.to_vec())?;
    let mut provenance = BTreeMap::new();
    merge_reference_map(
        &mut provenance,
        provenance_refs.to_vec(),
        "provenance",
        "provenance",
    )?;
    let mut facts = BTreeMap::new();
    merge_reference_map(&mut facts, fact_refs.to_vec(), "fact", "claim")?;
    if bodies.keys().cloned().collect::<BTreeSet<_>>() != memory_ids
        || provenance.keys().cloned().collect::<BTreeSet<_>>() != memory_ids
        || facts.keys().cloned().collect::<BTreeSet<_>>() != fact_ids
        || body_refs.len() != memory_ids.len()
        || provenance_refs.len() != memory_ids.len()
        || fact_refs.len() != fact_ids.len()
        || bodies.values().any(|hashes| hashes.len() != 1)
    {
        return Err(eyre!(
            "{label} must bind exactly one body and provenance per memory and one claim per fact"
        ));
    }
    Ok(())
}

fn collect_markdown_files(dir: &Path, paths: &mut Vec<PathBuf>) -> Result<()> {
    if let Some(logical) = transaction::transaction_paths_under(dir, true)? {
        paths.extend(
            logical
                .into_iter()
                .filter(|path| path.extension().is_some_and(|extension| extension == "md")),
        );
        return Ok(());
    }
    ensure_existing_regular_dir(dir, "conflict ledger")?;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(eyre!(
                "conflict ledger path {} must not be a symlink",
                path.display()
            ));
        }
        if metadata.is_dir() {
            collect_markdown_files(&path, paths)?;
        } else if metadata.is_file() && path.extension().is_some_and(|extension| extension == "md")
        {
            paths.push(path);
        }
    }
    Ok(())
}

impl HistoryEvent {
    fn from_item(
        event: &str,
        item: &ConflictBatchItem,
        actor: Option<&str>,
        reason: Option<&str>,
    ) -> Self {
        Self {
            ledger_version: item.ledger_version,
            event: event.to_string(),
            batch_id: item.batch_id.clone(),
            conflict_id: item.conflict_id.clone(),
            evidence_hash: item.evidence_hash.clone(),
            risk: item.risk,
            recommended_risk: item.recommended_risk,
            memory_ids: item.memory_ids.clone(),
            body_refs: item.body_refs.clone(),
            provenance_refs: item.provenance_refs.clone(),
            fact_refs: item.fact_refs.clone(),
            decision: item
                .decision
                .or(item.recommended_decision)
                .map(|decision| decision.to_string()),
            keep: item.keep.clone().or_else(|| item.recommended_keep.clone()),
            effective_at: item
                .effective_at
                .clone()
                .or_else(|| item.recommended_at.clone()),
            actor: actor.map(str::to_string),
            approval_id: (event == "human-decided")
                .then(|| item.human_approval_id.clone())
                .flatten(),
            approval_action: (event == "human-decided")
                .then(|| item.human_approval_action.clone())
                .flatten(),
            approval_subject_digest: (event == "human-decided")
                .then(|| item.human_approval_subject_digest.clone())
                .flatten(),
            reason: reason.map(str::to_string),
            occurred_at: semantic::now_unix_seconds().to_string(),
            review_digest: None,
            recommendation_revision: (event != "created" && item.recommendation_revision > 0)
                .then_some(item.recommendation_revision),
            human_revision: matches!(event, "human-decided" | "applied")
                .then_some(item.human_revision),
        }
    }
}

fn write_history_event(workspace: &Workspace, event: &HistoryEvent) -> Result<bool> {
    let raw = render_history_event(event);
    let event_id = semantic::strong_id("event", &raw);
    let dir = history_conflict_dir(workspace, &event.conflict_id)?;
    workspace::ensure_regular_directory(&dir, "conflict history")?;
    let path = dir.join(format!("{event_id}.md"));
    write_new_or_identical(&path, &raw, "conflict history")
}

fn render_batch(batch: &ConflictBatch) -> String {
    let fields = match batch.ledger_version {
        LEGACY_LEDGER_VERSION => vec![
            (
                "record_type",
                FieldValue::Scalar("conflict-batch".to_string()),
            ),
            (
                "version",
                FieldValue::Scalar(LEGACY_LEDGER_VERSION.to_string()),
            ),
            ("batch_id", FieldValue::Scalar(batch.id.clone())),
            ("state", FieldValue::Scalar(batch.state.label().to_string())),
            ("created_at", FieldValue::Scalar(batch.created_at.clone())),
            ("conflict_ids", FieldValue::List(batch.conflict_ids.clone())),
            ("approved_digest", optional_scalar(&batch.approved_digest)),
            (
                "final_approved_by",
                optional_scalar(&batch.final_approved_by),
            ),
            ("applied_at", optional_scalar(&batch.applied_at)),
        ],
        CURRENT_LEDGER_VERSION => vec![
            (
                "record_type",
                FieldValue::Scalar("conflict-batch".to_string()),
            ),
            (
                "version",
                FieldValue::Scalar(CURRENT_LEDGER_VERSION.to_string()),
            ),
            ("batch_id", FieldValue::Scalar(batch.id.clone())),
            ("state", FieldValue::Scalar(batch.state.label().to_string())),
            ("created_at", FieldValue::Scalar(batch.created_at.clone())),
            ("conflict_ids", FieldValue::List(batch.conflict_ids.clone())),
            ("approved_digest", optional_scalar(&batch.approved_digest)),
            (
                "final_approved_by",
                optional_scalar(&batch.final_approved_by),
            ),
            (
                "final_approval_id",
                optional_scalar(&batch.final_approval_id),
            ),
            (
                "final_approval_subject_digest",
                optional_scalar(&batch.final_approval_subject_digest),
            ),
            ("applied_at", optional_scalar(&batch.applied_at)),
        ],
        version => panic!("unsupported conflict batch ledger version {version}"),
    };
    format!(
        "{}\n# Conflict Batch {}\n",
        frontmatter::render_frontmatter(&fields).trim_end(),
        batch.id
    )
}

fn parse_batch(path: &Path, raw: &str) -> Result<ConflictBatch> {
    let (fields, _) = frontmatter::split_document(raw)?;
    let ledger_version = parse_ledger_version(&fields)?;
    let mut allowed = vec![
        "record_type",
        "version",
        "batch_id",
        "state",
        "created_at",
        "conflict_ids",
        "approved_digest",
        "final_approved_by",
        "applied_at",
    ];
    if ledger_version == CURRENT_LEDGER_VERSION {
        allowed.push("final_approval_id");
        allowed.push("final_approval_subject_digest");
        require_field(&fields, "final_approval_id")?;
        require_field(&fields, "final_approval_subject_digest")?;
    }
    validate_fields(&fields, &allowed)?;
    require_value(&fields, "record_type", "conflict-batch")?;
    let id = required_scalar(&fields, "batch_id")?;
    validate_id(&id, "batch")?;
    let file_batch = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .ok_or_else(|| eyre!("batch path must have a valid UTF-8 directory name"))?;
    if file_batch != id {
        return Err(eyre!(
            "batch directory {file_batch:?} does not match batch_id {id:?}"
        ));
    }
    let state = BatchState::from_str(&required_scalar(&fields, "state")?)?;
    let created_at = required_time(&fields, "created_at")?;
    let conflict_ids = frontmatter::get_list(&fields, "conflict_ids");
    if conflict_ids.is_empty() {
        return Err(eyre!("conflict batch must contain at least one conflict"));
    }
    validate_unique_ids(&conflict_ids, "conflict")?;
    let approved_digest = frontmatter::get_optional_scalar(&fields, "approved_digest")?;
    if let Some(digest) = &approved_digest {
        validate_id(digest, "review")?;
    }
    let final_approved_by = frontmatter::get_optional_scalar(&fields, "final_approved_by")?;
    let final_approval_id = if ledger_version == CURRENT_LEDGER_VERSION {
        frontmatter::get_optional_scalar(&fields, "final_approval_id")?
    } else {
        None
    };
    if let Some(approval_id) = final_approval_id.as_deref() {
        validate_approval_id(approval_id)?;
    }
    let final_approval_subject_digest = if ledger_version == CURRENT_LEDGER_VERSION {
        frontmatter::get_optional_scalar(&fields, "final_approval_subject_digest")?
    } else {
        None
    };
    if let Some(digest) = final_approval_subject_digest.as_deref() {
        parse_sha256_digest(digest, "final approval subject digest")?;
    }
    let applied_at = frontmatter::get_optional_scalar(&fields, "applied_at")?;
    match state {
        BatchState::Draft
            if approved_digest.is_none()
                && final_approved_by.is_none()
                && final_approval_id.is_none()
                && final_approval_subject_digest.is_none()
                && applied_at.is_none() => {}
        BatchState::Applied
            if approved_digest.is_some()
                && final_approved_by.is_some()
                && (ledger_version == LEGACY_LEDGER_VERSION || final_approval_id.is_some())
                && (ledger_version == LEGACY_LEDGER_VERSION
                    || final_approval_subject_digest.is_some())
                && applied_at.is_some() =>
        {
            validate_actor(final_approved_by.as_deref().unwrap(), "final_approved_by")?;
            parse_i64(applied_at.as_deref().unwrap())?;
        }
        _ => return Err(eyre!("conflict batch state metadata is incomplete")),
    }
    Ok(ConflictBatch {
        ledger_version,
        id,
        state,
        created_at,
        conflict_ids,
        approved_digest,
        final_approved_by,
        final_approval_id,
        final_approval_subject_digest,
        applied_at,
    })
}

fn render_item(item: &ConflictBatchItem) -> String {
    let mut fields = vec![
        (
            "record_type",
            FieldValue::Scalar("conflict-batch-item".to_string()),
        ),
        (
            "version",
            FieldValue::Scalar(item.ledger_version.to_string()),
        ),
        ("batch_id", FieldValue::Scalar(item.batch_id.clone())),
        ("conflict_id", FieldValue::Scalar(item.conflict_id.clone())),
        (
            "evidence_hash",
            FieldValue::Scalar(item.evidence_hash.clone()),
        ),
        ("kind", FieldValue::Scalar(item.kind.to_string())),
        ("risk", FieldValue::Scalar(item.risk.label().to_string())),
        (
            "recommended_risk",
            item.recommended_risk
                .map(|value| FieldValue::Scalar(value.label().to_string()))
                .unwrap_or(FieldValue::Null),
        ),
        ("memory_ids", FieldValue::List(item.memory_ids.clone())),
        ("fact_ids", FieldValue::List(item.fact_ids.clone())),
        ("body_refs", FieldValue::List(item.body_refs.clone())),
        (
            "provenance_refs",
            FieldValue::List(item.provenance_refs.clone()),
        ),
        ("fact_refs", FieldValue::List(item.fact_refs.clone())),
        (
            "recommended_decision",
            item.recommended_decision
                .map(|value| FieldValue::Scalar(value.to_string()))
                .unwrap_or(FieldValue::Null),
        ),
        ("recommended_keep", optional_scalar(&item.recommended_keep)),
        ("recommended_at", optional_scalar(&item.recommended_at)),
        (
            "recommendation_reason",
            optional_scalar(&item.recommendation_reason),
        ),
        ("recommended_by", optional_scalar(&item.recommended_by)),
        (
            "recommendation_at",
            optional_scalar(&item.recommendation_at),
        ),
        (
            "recommendation_revision",
            FieldValue::Scalar(item.recommendation_revision.to_string()),
        ),
        (
            "decision",
            item.decision
                .map(|value| FieldValue::Scalar(value.to_string()))
                .unwrap_or(FieldValue::Null),
        ),
        ("keep", optional_scalar(&item.keep)),
        ("effective_at", optional_scalar(&item.effective_at)),
        ("human_reason", optional_scalar(&item.human_reason)),
        ("human_decided_by", optional_scalar(&item.human_decided_by)),
        ("human_decided_at", optional_scalar(&item.human_decided_at)),
        (
            "human_revision",
            FieldValue::Scalar(item.human_revision.to_string()),
        ),
    ];
    match item.ledger_version {
        LEGACY_LEDGER_VERSION => {}
        CURRENT_LEDGER_VERSION => {
            let index = fields
                .iter()
                .position(|(key, _)| *key == "human_decided_at")
                .expect("human_decided_at is a fixed item field");
            fields.splice(
                index..index,
                [
                    (
                        "human_approval_id",
                        optional_scalar(&item.human_approval_id),
                    ),
                    (
                        "human_approval_action",
                        optional_scalar(&item.human_approval_action),
                    ),
                    (
                        "human_approval_subject_digest",
                        optional_scalar(&item.human_approval_subject_digest),
                    ),
                ],
            );
        }
        version => panic!("unsupported conflict batch item ledger version {version}"),
    }
    format!(
        "{}\n# Conflict Batch Item {}\n",
        frontmatter::render_frontmatter(&fields).trim_end(),
        item.conflict_id
    )
}

fn parse_item(path: &Path, raw: &str) -> Result<ConflictBatchItem> {
    let (fields, _) = frontmatter::split_document(raw)?;
    let ledger_version = parse_ledger_version(&fields)?;
    let mut allowed = vec![
        "record_type",
        "version",
        "batch_id",
        "conflict_id",
        "evidence_hash",
        "kind",
        "risk",
        "recommended_risk",
        "memory_ids",
        "fact_ids",
        "body_refs",
        "provenance_refs",
        "fact_refs",
        "recommended_decision",
        "recommended_keep",
        "recommended_at",
        "recommendation_reason",
        "recommended_by",
        "recommendation_at",
        "recommendation_revision",
        "decision",
        "keep",
        "effective_at",
        "human_reason",
        "human_decided_by",
        "human_decided_at",
        "human_revision",
    ];
    if ledger_version == CURRENT_LEDGER_VERSION {
        allowed.push("human_approval_id");
        allowed.push("human_approval_action");
        allowed.push("human_approval_subject_digest");
        require_field(&fields, "human_approval_id")?;
        require_field(&fields, "human_approval_action")?;
        require_field(&fields, "human_approval_subject_digest")?;
    }
    validate_fields(&fields, &allowed)?;
    require_value(&fields, "record_type", "conflict-batch-item")?;
    let batch_id = required_scalar(&fields, "batch_id")?;
    validate_id(&batch_id, "batch")?;
    let conflict_id = required_scalar(&fields, "conflict_id")?;
    validate_id(&conflict_id, "conflict")?;
    let file_id = path
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or_else(|| eyre!("batch item filename must be valid UTF-8"))?;
    if file_id != conflict_id {
        return Err(eyre!(
            "batch item filename {file_id:?} does not match conflict_id {conflict_id:?}"
        ));
    }
    let evidence_hash = required_scalar(&fields, "evidence_hash")?;
    validate_id(&evidence_hash, "evidence")?;
    let kind = ConflictKind::from_str(&required_scalar(&fields, "kind")?)?;
    let risk = Risk::from_str(&required_scalar(&fields, "risk")?)?;
    let recommended_risk = frontmatter::get_optional_scalar(&fields, "recommended_risk")?
        .as_deref()
        .map(Risk::from_str)
        .transpose()?;
    let memory_ids = frontmatter::get_list(&fields, "memory_ids");
    if memory_ids.is_empty() {
        return Err(eyre!(
            "conflict batch item must preserve its source memory ids"
        ));
    }
    validate_unique_strings(&memory_ids, "memory_ids")?;
    let fact_ids = frontmatter::get_list(&fields, "fact_ids");
    validate_unique_strings(&fact_ids, "fact_ids")?;
    match kind {
        ConflictKind::ExactActiveDuplicate if memory_ids.len() < 2 => {
            return Err(eyre!(
                "duplicate conflict batch item must preserve at least two source memories"
            ));
        }
        ConflictKind::ExclusiveCurrent if fact_ids.len() < 2 => {
            return Err(eyre!(
                "exclusive-current batch item must preserve at least two source facts"
            ));
        }
        _ => {}
    }
    let body_refs = frontmatter::get_list(&fields, "body_refs");
    let provenance_refs = frontmatter::get_list(&fields, "provenance_refs");
    let fact_refs = frontmatter::get_list(&fields, "fact_refs");
    validate_frozen_references(
        &memory_ids,
        &fact_ids,
        &body_refs,
        &provenance_refs,
        &fact_refs,
        "conflict batch item",
    )?;
    let recommended_decision = frontmatter::get_optional_scalar(&fields, "recommended_decision")?
        .as_deref()
        .map(ConflictDecision::from_str)
        .transpose()?;
    let recommended_keep = frontmatter::get_optional_scalar(&fields, "recommended_keep")?;
    let recommended_at = frontmatter::get_optional_scalar(&fields, "recommended_at")?;
    let recommendation_reason = frontmatter::get_optional_scalar(&fields, "recommendation_reason")?;
    let recommended_by = frontmatter::get_optional_scalar(&fields, "recommended_by")?;
    let recommendation_at = frontmatter::get_optional_scalar(&fields, "recommendation_at")?;
    let recommendation_revision = required_revision(&fields, "recommendation_revision")?;
    validate_optional_review_group(
        recommended_decision.is_some(),
        recommended_by.as_deref(),
        recommendation_at.as_deref(),
        "recommendation",
    )?;
    if recommended_decision.is_some() != (recommendation_revision > 0) {
        return Err(eyre!(
            "recommendation decision and recommendation_revision must be present together"
        ));
    }
    if recommended_risk.is_some() && recommended_decision.is_none() {
        return Err(eyre!(
            "recommended_risk requires an advisory recommendation"
        ));
    }
    let decision = frontmatter::get_optional_scalar(&fields, "decision")?
        .as_deref()
        .map(ConflictDecision::from_str)
        .transpose()?;
    let keep = frontmatter::get_optional_scalar(&fields, "keep")?;
    let effective_at = frontmatter::get_optional_scalar(&fields, "effective_at")?;
    let human_reason = frontmatter::get_optional_scalar(&fields, "human_reason")?;
    let human_decided_by = frontmatter::get_optional_scalar(&fields, "human_decided_by")?;
    let human_approval_id = if ledger_version == CURRENT_LEDGER_VERSION {
        frontmatter::get_optional_scalar(&fields, "human_approval_id")?
    } else {
        None
    };
    if let Some(approval_id) = human_approval_id.as_deref() {
        validate_approval_id(approval_id)?;
    }
    let human_approval_action = if ledger_version == CURRENT_LEDGER_VERSION {
        frontmatter::get_optional_scalar(&fields, "human_approval_action")?
    } else {
        None
    };
    let human_approval_subject_digest = if ledger_version == CURRENT_LEDGER_VERSION {
        frontmatter::get_optional_scalar(&fields, "human_approval_subject_digest")?
    } else {
        None
    };
    match (
        human_approval_id.as_deref(),
        human_approval_action.as_deref(),
        human_approval_subject_digest.as_deref(),
    ) {
        (None, None, None) => {}
        (Some(_), Some(action), Some(digest)) => {
            validate_review_approval_action(action)?;
            parse_sha256_digest(digest, "human approval subject digest")?;
        }
        _ => {
            return Err(eyre!(
                "human approval id, action, and subject digest must be all present or all null"
            ));
        }
    }
    let human_decided_at = frontmatter::get_optional_scalar(&fields, "human_decided_at")?;
    let human_revision = required_revision(&fields, "human_revision")?;
    validate_optional_review_group(
        decision.is_some(),
        human_decided_by.as_deref(),
        human_decided_at.as_deref(),
        "human decision",
    )?;
    if human_approval_id.is_some() && decision.is_none() {
        return Err(eyre!("human_approval_id requires a human decision"));
    }
    if decision.is_some() != (human_revision > 0) {
        return Err(eyre!(
            "human decision and human_revision must be present together"
        ));
    }
    validate_optional_reason(recommendation_reason.as_deref(), "recommendation reason")?;
    validate_optional_reason(human_reason.as_deref(), "human reason")?;
    let item = ConflictBatchItem {
        ledger_version,
        batch_id,
        conflict_id,
        evidence_hash,
        kind,
        risk,
        recommended_risk,
        memory_ids,
        fact_ids,
        body_refs,
        provenance_refs,
        fact_refs,
        recommended_decision,
        recommended_keep,
        recommended_at,
        recommendation_reason,
        recommended_by,
        recommendation_at,
        recommendation_revision,
        decision,
        keep,
        effective_at,
        human_reason,
        human_decided_by,
        human_approval_id,
        human_approval_action,
        human_approval_subject_digest,
        human_decided_at,
        human_revision,
    };
    if let Some(decision) = item.recommended_decision {
        validate_choice(
            &item,
            decision,
            item.recommended_keep.as_deref(),
            item.recommended_at.as_deref().map(parse_i64).transpose()?,
        )?;
    }
    if item.risk == Risk::Critical
        && item
            .recommended_risk
            .is_some_and(|recommended| recommended != Risk::Critical)
    {
        return Err(eyre!(
            "recommendation cannot de-escalate critical conflict {}",
            item.conflict_id
        ));
    }
    if let Some(decision) = item.decision {
        validate_choice(
            &item,
            decision,
            item.keep.as_deref(),
            item.effective_at.as_deref().map(parse_i64).transpose()?,
        )?;
    }
    Ok(item)
}

fn render_history_event(event: &HistoryEvent) -> String {
    let mut fields = vec![
        (
            "record_type",
            FieldValue::Scalar("conflict-history".to_string()),
        ),
        (
            "version",
            FieldValue::Scalar(event.ledger_version.to_string()),
        ),
        ("event", FieldValue::Scalar(event.event.clone())),
        ("batch_id", FieldValue::Scalar(event.batch_id.clone())),
        ("conflict_id", FieldValue::Scalar(event.conflict_id.clone())),
        (
            "evidence_hash",
            FieldValue::Scalar(event.evidence_hash.clone()),
        ),
        ("risk", FieldValue::Scalar(event.risk.label().to_string())),
        (
            "recommended_risk",
            event
                .recommended_risk
                .map(|value| FieldValue::Scalar(value.label().to_string()))
                .unwrap_or(FieldValue::Null),
        ),
        ("memory_ids", FieldValue::List(event.memory_ids.clone())),
        ("body_refs", FieldValue::List(event.body_refs.clone())),
        (
            "provenance_refs",
            FieldValue::List(event.provenance_refs.clone()),
        ),
        ("fact_refs", FieldValue::List(event.fact_refs.clone())),
        ("decision", optional_scalar(&event.decision)),
        ("keep", optional_scalar(&event.keep)),
        ("effective_at", optional_scalar(&event.effective_at)),
        ("actor", optional_scalar(&event.actor)),
        ("reason", optional_scalar(&event.reason)),
        ("occurred_at", FieldValue::Scalar(event.occurred_at.clone())),
        ("review_digest", optional_scalar(&event.review_digest)),
        (
            "recommendation_revision",
            optional_revision(event.recommendation_revision),
        ),
        ("human_revision", optional_revision(event.human_revision)),
    ];
    match event.ledger_version {
        LEGACY_LEDGER_VERSION => {}
        CURRENT_LEDGER_VERSION if matches!(event.event.as_str(), "human-decided" | "applied") => {
            let index = fields
                .iter()
                .position(|(key, _)| *key == "reason")
                .expect("reason is a fixed history field");
            fields.splice(
                index..index,
                [
                    (
                        "approval_id",
                        FieldValue::Scalar(
                            event
                                .approval_id
                                .clone()
                                .expect("v3 human history requires an approval id"),
                        ),
                    ),
                    (
                        "approval_action",
                        FieldValue::Scalar(
                            event
                                .approval_action
                                .clone()
                                .expect("v3 human history requires an approval action"),
                        ),
                    ),
                    (
                        "approval_subject_digest",
                        FieldValue::Scalar(
                            event
                                .approval_subject_digest
                                .clone()
                                .expect("v3 human history requires an approval subject digest"),
                        ),
                    ),
                ],
            );
        }
        CURRENT_LEDGER_VERSION => {}
        version => panic!("unsupported conflict history ledger version {version}"),
    }
    format!(
        "{}\n# Conflict History: {}\n",
        frontmatter::render_frontmatter(&fields).trim_end(),
        event.event
    )
}

fn parse_recommendation_manifest(path: &Path) -> Result<RecommendationManifest> {
    let before = fs::symlink_metadata(path).wrap_err_with(|| {
        format!(
            "failed to inspect recommendation manifest {}",
            path.display()
        )
    })?;
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(eyre!(
            "recommendation manifest {} must be a regular file",
            path.display()
        ));
    }
    if before.len() > MAX_RECOMMENDATION_BYTES {
        return Err(eyre!(
            "recommendation manifest {} exceeds {} bytes",
            path.display(),
            MAX_RECOMMENDATION_BYTES
        ));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .open(path)
        .wrap_err_with(|| format!("failed to open recommendation manifest {}", path.display()))?;
    let opened = file.metadata()?;
    let after = fs::symlink_metadata(path).wrap_err_with(|| {
        format!(
            "failed to re-inspect recommendation manifest {}",
            path.display()
        )
    })?;
    if after.file_type().is_symlink() || !after.is_file() || !same_file_identity(&opened, &after) {
        return Err(eyre!(
            "recommendation manifest {} changed while being opened",
            path.display()
        ));
    }
    use std::io::Read as _;
    let mut bytes = Vec::new();
    file.take(MAX_RECOMMENDATION_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECOMMENDATION_BYTES {
        return Err(eyre!(
            "recommendation manifest {} exceeds {} bytes",
            path.display(),
            MAX_RECOMMENDATION_BYTES
        ));
    }
    let raw = String::from_utf8(bytes).wrap_err_with(|| {
        format!(
            "recommendation manifest {} is not valid UTF-8",
            path.display()
        )
    })?;
    toml::from_str(&raw).wrap_err("invalid recommendation TOML")
}

#[cfg(unix)]
fn same_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.len() == right.len()
        && left.modified().ok() == right.modified().ok()
        && left.created().ok() == right.created().ok()
}

fn parse_i64(value: &str) -> Result<i64> {
    value
        .parse::<i64>()
        .map_err(|_| eyre!("expected signed 64-bit unix seconds, got {value:?}"))
}

fn required<'a>(value: Option<&'a str>, label: &str) -> Result<&'a str> {
    value
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| eyre!("missing required {label}"))
}

fn ensure_draft(batch: &ConflictBatch) -> Result<()> {
    if batch.state != BatchState::Draft {
        return Err(eyre!("conflict batch {} is already applied", batch.id));
    }
    Ok(())
}

fn validate_actor(value: &str, label: &str) -> Result<()> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(eyre!("{label} must be a non-empty single line"));
    }
    Ok(())
}

fn validate_review_approval_action(action: &str) -> Result<()> {
    if matches!(action, "batch-review" | "accept" | "resolve") {
        Ok(())
    } else {
        Err(eyre!(
            "unsupported conflict review approval action {action:?}"
        ))
    }
}

fn hex_digest(digest: &[u8; 32]) -> String {
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut encoded, "{byte:02x}").expect("writing to a String cannot fail");
    }
    encoded
}

fn parse_sha256_digest(value: &str, label: &str) -> Result<[u8; 32]> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(eyre!(
            "{label} must be exactly 64 lowercase hexadecimal digits"
        ));
    }
    let mut digest = [0u8; 32];
    for (index, pair) in value.as_bytes().chunks_exact(2).enumerate() {
        let pair = std::str::from_utf8(pair).expect("validated ASCII hex is UTF-8");
        digest[index] = u8::from_str_radix(pair, 16)
            .expect("validated lowercase hexadecimal pair parses as u8");
    }
    Ok(digest)
}

fn validate_optional_reason(value: Option<&str>, label: &str) -> Result<()> {
    if value.is_some_and(|value| value.trim().is_empty() || value.chars().any(char::is_control)) {
        return Err(eyre!("{label} must be a non-empty single line"));
    }
    Ok(())
}

fn validate_optional_review_group(
    has_decision: bool,
    actor: Option<&str>,
    at: Option<&str>,
    label: &str,
) -> Result<()> {
    match (has_decision, actor, at) {
        (false, None, None) => Ok(()),
        (true, Some(actor), Some(at)) => {
            validate_actor(actor, label)?;
            parse_i64(at)?;
            Ok(())
        }
        _ => Err(eyre!("{label} metadata must be all present or all null")),
    }
}

fn validate_id(value: &str, prefix: &str) -> Result<()> {
    let Some(hash) = value.strip_prefix(&format!("{prefix}-")) else {
        return Err(eyre!("{prefix} id {value:?} has an invalid prefix"));
    };
    let valid_legacy = hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    let valid_sha256 = hash.strip_prefix("sha256-").is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    });
    if !valid_legacy && !valid_sha256 {
        return Err(eyre!(
            "{prefix} id {value:?} must use 16 hex digits or sha256- followed by 64 hex digits"
        ));
    }
    Ok(())
}

fn validate_approval_id(value: &str) -> Result<()> {
    let valid = value
        .strip_prefix("approval-sha256-")
        .is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        });
    if !valid {
        return Err(eyre!(
            "approval id must use approval-sha256- followed by 64 lowercase hexadecimal digits"
        ));
    }
    Ok(())
}

fn validate_unique_ids(values: &[String], prefix: &str) -> Result<()> {
    validate_unique_strings(values, prefix)?;
    for value in values {
        validate_id(value, prefix)?;
    }
    Ok(())
}

fn validate_unique_strings(values: &[String], label: &str) -> Result<()> {
    let unique = values.iter().collect::<BTreeSet<_>>();
    if unique.len() != values.len() {
        return Err(eyre!("{label} must not contain duplicates"));
    }
    Ok(())
}

fn validate_fields(fields: &frontmatter::Frontmatter, allowed: &[&str]) -> Result<()> {
    let allowed = allowed.iter().copied().collect::<BTreeSet<_>>();
    if let Some(key) = fields.keys().find(|key| !allowed.contains(key.as_str())) {
        return Err(eyre!("unknown field {key:?}"));
    }
    Ok(())
}

fn parse_ledger_version(fields: &frontmatter::Frontmatter) -> Result<u32> {
    let raw = required_scalar(fields, "version")?;
    match raw.as_str() {
        "2" => Ok(LEGACY_LEDGER_VERSION),
        "3" => Ok(CURRENT_LEDGER_VERSION),
        _ => Err(eyre!(
            "unsupported conflict ledger version {raw:?}; supported versions are {LEGACY_LEDGER_VERSION} and {CURRENT_LEDGER_VERSION}"
        )),
    }
}

fn require_field(fields: &frontmatter::Frontmatter, key: &str) -> Result<()> {
    if fields.contains_key(key) {
        Ok(())
    } else {
        Err(eyre!("missing required field {key:?}"))
    }
}

fn require_value(fields: &frontmatter::Frontmatter, key: &str, expected: &str) -> Result<()> {
    let actual = required_scalar(fields, key)?;
    if actual != expected {
        return Err(eyre!("field {key:?} must be {expected:?}, got {actual:?}"));
    }
    Ok(())
}

fn required_scalar(fields: &frontmatter::Frontmatter, key: &str) -> Result<String> {
    frontmatter::get_optional_scalar(fields, key)?
        .ok_or_else(|| eyre!("missing required field {key:?}"))
}

fn required_time(fields: &frontmatter::Frontmatter, key: &str) -> Result<String> {
    let value = required_scalar(fields, key)?;
    parse_i64(&value)?;
    Ok(value)
}

fn required_revision(fields: &frontmatter::Frontmatter, key: &str) -> Result<u64> {
    required_scalar(fields, key)?
        .parse::<u64>()
        .map_err(|_| eyre!("{key} must be an unsigned integer"))
}

fn optional_scalar(value: &Option<String>) -> FieldValue {
    value
        .clone()
        .map(FieldValue::Scalar)
        .unwrap_or(FieldValue::Null)
}

fn optional_revision(value: Option<u64>) -> FieldValue {
    value
        .map(|revision| FieldValue::Scalar(revision.to_string()))
        .unwrap_or(FieldValue::Null)
}

fn ensure_batch_layout(workspace: &Workspace, batch_id: &str) -> Result<()> {
    validate_id(batch_id, "batch")?;
    workspace::ensure_regular_directory(&workspace.conflicts_dir(), "conflict ledger")?;
    workspace::ensure_regular_directory(&batches_dir(workspace), "conflict batches")?;
    workspace::ensure_regular_directory(&history_dir(workspace), "conflict history")?;
    let batch_dir = batch_dir(workspace, batch_id)?;
    workspace::ensure_regular_directory(&batch_dir, "conflict batch")?;
    workspace::ensure_regular_directory(&batch_dir.join("items"), "conflict batch items")
}

fn batches_dir(workspace: &Workspace) -> PathBuf {
    workspace.conflicts_dir().join("batches")
}

fn history_dir(workspace: &Workspace) -> PathBuf {
    workspace.conflicts_dir().join("history")
}

fn batch_dir(workspace: &Workspace, batch_id: &str) -> Result<PathBuf> {
    validate_id(batch_id, "batch")?;
    Ok(batches_dir(workspace).join(batch_id))
}

fn batch_manifest_path(workspace: &Workspace, batch_id: &str) -> Result<PathBuf> {
    Ok(batch_dir(workspace, batch_id)?.join("batch.md"))
}

fn batch_item_path(workspace: &Workspace, batch_id: &str, conflict_id: &str) -> Result<PathBuf> {
    validate_id(conflict_id, "conflict")?;
    Ok(batch_dir(workspace, batch_id)?
        .join("items")
        .join(format!("{conflict_id}.md")))
}

fn history_conflict_dir(workspace: &Workspace, conflict_id: &str) -> Result<PathBuf> {
    validate_id(conflict_id, "conflict")?;
    workspace::ensure_regular_directory(&workspace.conflicts_dir(), "conflict ledger")?;
    workspace::ensure_regular_directory(&history_dir(workspace), "conflict history")?;
    Ok(history_dir(workspace).join(conflict_id))
}

fn ensure_existing_regular_dir(path: &Path, label: &str) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .wrap_err_with(|| format!("failed to inspect {label} {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(eyre!(
            "{label} path {} must be a regular directory",
            path.display()
        ));
    }
    Ok(())
}

fn read_regular(path: &Path, label: &str) -> Result<String> {
    match transaction::transaction_path_entry(path)? {
        transaction::TransactionPathEntry::Live => {}
        transaction::TransactionPathEntry::Regular { bytes, .. } => {
            return String::from_utf8(bytes)
                .wrap_err_with(|| format!("{label} {} is not valid UTF-8", path.display()));
        }
        transaction::TransactionPathEntry::Absent => {
            return Err(eyre!("{label} path {} is absent", path.display()));
        }
        transaction::TransactionPathEntry::Symlink { .. }
        | transaction::TransactionPathEntry::Directory => {
            return Err(eyre!(
                "{label} path {} must be a regular file",
                path.display()
            ));
        }
    }
    let before = fs::symlink_metadata(path)
        .wrap_err_with(|| format!("failed to inspect {label} {}", path.display()))?;
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(eyre!(
            "{label} path {} must be a regular file",
            path.display()
        ));
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .open(path)
        .wrap_err_with(|| format!("failed to open {label} {}", path.display()))?;
    let opened = file.metadata()?;
    let after = fs::symlink_metadata(path)
        .wrap_err_with(|| format!("failed to re-inspect {label} {}", path.display()))?;
    if after.file_type().is_symlink() || !after.is_file() || !same_file_identity(&opened, &after) {
        return Err(eyre!(
            "{label} path {} changed while being opened",
            path.display()
        ));
    }
    use std::io::Read as _;
    let mut raw = String::new();
    file.read_to_string(&mut raw)
        .wrap_err_with(|| format!("failed to read {label} {}", path.display()))?;
    Ok(raw)
}

fn write_new_regular(path: &Path, raw: &str, label: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_existing_regular_dir(parent, label)?;
    }
    transaction::create_owned_regular(path, raw.as_bytes())
        .wrap_err_with(|| format!("failed to create {label} {}", path.display()))
}

fn write_existing_regular(path: &Path, raw: &str, label: &str) -> Result<()> {
    match transaction::transaction_path_entry(path)? {
        transaction::TransactionPathEntry::Live => {}
        transaction::TransactionPathEntry::Regular { .. } => {
            return transaction::write_owned_regular(path, raw.as_bytes())
                .wrap_err_with(|| format!("failed to write {label} {}", path.display()));
        }
        transaction::TransactionPathEntry::Absent => {
            return Err(eyre!("{label} path {} is absent", path.display()));
        }
        transaction::TransactionPathEntry::Symlink { .. }
        | transaction::TransactionPathEntry::Directory => {
            return Err(eyre!(
                "{label} path {} must be a regular file",
                path.display()
            ));
        }
    }
    let before = fs::symlink_metadata(path)
        .wrap_err_with(|| format!("failed to inspect {label} {}", path.display()))?;
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(eyre!(
            "{label} path {} must be a regular file",
            path.display()
        ));
    }
    transaction::write_owned_regular(path, raw.as_bytes())
        .wrap_err_with(|| format!("failed to write {label} {}", path.display()))
}

fn write_new_or_identical(path: &Path, raw: &str, label: &str) -> Result<bool> {
    match transaction::transaction_path_entry(path)? {
        transaction::TransactionPathEntry::Live => {}
        transaction::TransactionPathEntry::Regular { bytes, .. } => {
            let existing = String::from_utf8(bytes)
                .wrap_err_with(|| format!("{label} {} is not valid UTF-8", path.display()))?;
            return if existing == raw {
                Ok(false)
            } else {
                Err(eyre!("append-only {label} collision at {}", path.display()))
            };
        }
        transaction::TransactionPathEntry::Absent => {
            write_new_regular(path, raw, label)?;
            return Ok(true);
        }
        transaction::TransactionPathEntry::Symlink { .. }
        | transaction::TransactionPathEntry::Directory => {
            return Err(eyre!(
                "{label} path {} must be a regular file",
                path.display()
            ));
        }
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(eyre!(
            "{label} path {} must be a regular file",
            path.display()
        )),
        Ok(_) => {
            let existing = read_regular(path, label)?;
            if existing == raw {
                Ok(false)
            } else {
                Err(eyre!("append-only {label} collision at {}", path.display()))
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            write_new_regular(path, raw, label)?;
            Ok(true)
        }
        Err(err) => Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_item(version: u32, suffix: char) -> ConflictBatchItem {
        let approval = (version == CURRENT_LEDGER_VERSION)
            .then(|| format!("approval-sha256-{}", suffix.to_string().repeat(64)));
        ConflictBatchItem {
            ledger_version: version,
            batch_id: "batch-0000000000000000".to_string(),
            conflict_id: "conflict-1111111111111111".to_string(),
            evidence_hash: "evidence-2222222222222222".to_string(),
            kind: ConflictKind::ExactActiveDuplicate,
            risk: Risk::Normal,
            recommended_risk: None,
            memory_ids: vec!["memory-a".to_string(), "memory-b".to_string()],
            fact_ids: Vec::new(),
            body_refs: vec![
                "memory-a=body-aaaaaaaaaaaaaaaa".to_string(),
                "memory-b=body-bbbbbbbbbbbbbbbb".to_string(),
            ],
            provenance_refs: vec![
                "memory-a=provenance-aaaaaaaaaaaaaaaa".to_string(),
                "memory-b=provenance-bbbbbbbbbbbbbbbb".to_string(),
            ],
            fact_refs: Vec::new(),
            recommended_decision: None,
            recommended_keep: None,
            recommended_at: None,
            recommendation_reason: None,
            recommended_by: None,
            recommendation_at: None,
            recommendation_revision: 0,
            decision: Some(ConflictDecision::KeepBoth),
            keep: None,
            effective_at: None,
            human_reason: Some("because".to_string()),
            human_decided_by: Some("alice".to_string()),
            human_approval_id: approval,
            human_approval_action: (version == CURRENT_LEDGER_VERSION)
                .then(|| "batch-review".to_string()),
            human_approval_subject_digest: (version == CURRENT_LEDGER_VERSION)
                .then(|| "1".repeat(64)),
            human_decided_at: Some("10".to_string()),
            human_revision: 1,
        }
    }

    fn fixture_batch(version: u32) -> ConflictBatch {
        ConflictBatch {
            ledger_version: version,
            id: "batch-0000000000000000".to_string(),
            state: BatchState::Draft,
            created_at: "1".to_string(),
            conflict_ids: vec!["conflict-1111111111111111".to_string()],
            approved_digest: None,
            final_approved_by: None,
            final_approval_id: None,
            final_approval_subject_digest: None,
            applied_at: None,
        }
    }

    fn fixture_conflict(item: &ConflictBatchItem) -> Conflict {
        Conflict {
            id: item.conflict_id.clone(),
            kind: item.kind,
            status: ConflictStatus::Open,
            evidence_hash: item.evidence_hash.clone(),
            acceptance: None,
            scope: crate::memory::MemoryScope::User,
            subject_id: None,
            subject: None,
            relation: None,
            members: item
                .memory_ids
                .iter()
                .map(|memory_id| crate::conflict::ConflictMember {
                    memory_id: memory_id.clone(),
                    memory_path: format!("{memory_id}.md"),
                    memory_title: memory_id.clone(),
                    memory_type: crate::memory::MemoryType::Long,
                    memory_kind: crate::memory::MemoryKind::Fact,
                    tags: Vec::new(),
                    body_hash: "body-0000000000000000".to_string(),
                    source: None,
                    source_id: None,
                    excerpt: String::new(),
                    fact: None,
                })
                .collect(),
        }
    }

    fn fixture_history(
        event: &str,
        item: &ConflictBatchItem,
        ledger_version: u32,
    ) -> StructuredHistory {
        let human = event == "human-decided";
        StructuredHistory {
            ledger_version,
            event: event.to_string(),
            batch_id: item.batch_id.clone(),
            conflict_id: item.conflict_id.clone(),
            evidence_hash: item.evidence_hash.clone(),
            risk: item.risk,
            recommended_risk: item.recommended_risk,
            memory_ids: item.memory_ids.clone(),
            body_refs: item.body_refs.clone(),
            provenance_refs: item.provenance_refs.clone(),
            fact_refs: item.fact_refs.clone(),
            decision: human.then_some(ConflictDecision::KeepBoth),
            keep: None,
            effective_at: None,
            actor: Some(if human { "alice" } else { "rem" }.to_string()),
            approval_id: human.then(|| item.human_approval_id.clone()).flatten(),
            approval_action: human.then(|| item.human_approval_action.clone()).flatten(),
            approval_subject_digest: human
                .then(|| item.human_approval_subject_digest.clone())
                .flatten(),
            reason: human.then(|| "because".to_string()),
            occurred_at: if human { "10" } else { "1" }.to_string(),
            review_digest: None,
            recommendation_revision: None,
            human_revision: human.then_some(1),
        }
    }

    #[test]
    fn v2_parse_and_digest_remain_byte_exact() {
        let batch = fixture_batch(LEGACY_LEDGER_VERSION);
        let raw = render_batch(&batch);
        assert_eq!(
            raw,
            "---\nrecord_type: conflict-batch\nversion: 2\nbatch_id: batch-0000000000000000\nstate: draft\ncreated_at: 1\nconflict_ids: [conflict-1111111111111111]\napproved_digest: null\nfinal_approved_by: null\napplied_at: null\n---\n# Conflict Batch batch-0000000000000000\n"
        );
        let path = PathBuf::from("/tmp/batch-0000000000000000/batch.md");
        assert_eq!(parse_batch(&path, &raw).unwrap(), batch);
        assert!(parse_batch(&path, &raw.replace("version: 2", "version: 02")).is_err());

        let item = fixture_item(LEGACY_LEDGER_VERSION, 'a');
        let item_path = PathBuf::from("/tmp/conflict-1111111111111111.md");
        assert_eq!(parse_item(&item_path, &render_item(&item)).unwrap(), item);
        assert_eq!(
            review_digest_items(&batch, &[&item]),
            "review-sha256-616e76bf9f48abf0930502c76ff6c4abd7eea1edfec843fb6aede2691c290c14"
        );
    }

    #[test]
    fn v3_fields_are_strict_and_approval_changes_digest() {
        let batch = fixture_batch(CURRENT_LEDGER_VERSION);
        let item = fixture_item(CURRENT_LEDGER_VERSION, 'a');
        let raw = render_item(&item);
        assert!(raw.contains("human_approval_id: approval-sha256-"));
        assert!(raw.contains("human_approval_action: batch-review"));
        assert!(raw.contains("human_approval_subject_digest:"));
        let missing = raw
            .lines()
            .filter(|line| !line.starts_with("human_approval_id:"))
            .collect::<Vec<_>>()
            .join("\n");
        let path = PathBuf::from("/tmp/conflict-1111111111111111.md");
        assert!(parse_item(&path, &missing).is_err());
        let future = raw.replace("version: 3", "version: 4");
        assert!(parse_item(&path, &future).is_err());

        let baseline = review_digest_items(&batch, &[&item]);
        let changed = fixture_item(CURRENT_LEDGER_VERSION, 'b');
        assert_ne!(baseline, review_digest_items(&batch, &[&changed]));

        let legacy = render_item(&fixture_item(LEGACY_LEDGER_VERSION, 'a')).replace(
            "human_decided_at: 10",
            "human_approval_id: null\nhuman_decided_at: 10",
        );
        assert!(parse_item(&path, &legacy).is_err());
    }

    #[test]
    fn v3_item_and_history_and_apply_approval_ids_must_match() {
        let mut batch = fixture_batch(CURRENT_LEDGER_VERSION);
        let item = fixture_item(CURRENT_LEDGER_VERSION, 'a');
        let created = fixture_history("created", &item, CURRENT_LEDGER_VERSION);
        let mut human = fixture_history("human-decided", &item, CURRENT_LEDGER_VERSION);
        human.approval_id = Some(format!("approval-sha256-{}", "b".repeat(64)));
        let batches = BTreeMap::from([(batch.id.clone(), batch.clone())]);
        let items = BTreeMap::from([(
            (item.batch_id.clone(), item.conflict_id.clone()),
            item.clone(),
        )]);
        let error = validate_ledger_links(&batches, &items, &[created.clone(), human]).unwrap_err();
        assert!(error.to_string().contains("latest human-decision history"));

        let human = fixture_history("human-decided", &item, CURRENT_LEDGER_VERSION);
        let digest = review_digest_items(&batch, &[&item]);
        batch.state = BatchState::Applied;
        batch.approved_digest = Some(digest.clone());
        batch.final_approved_by = Some("approver".to_string());
        batch.final_approval_id = Some(format!("approval-sha256-{}", "c".repeat(64)));
        batch.final_approval_subject_digest = Some(hex_digest(
            &apply_subject_digest_from_parts(
                &batch.id,
                &digest,
                "approver",
                vec![(
                    item.conflict_id.clone(),
                    item.human_approval_id.clone().unwrap(),
                )],
            )
            .unwrap(),
        ));
        batch.applied_at = Some("11".to_string());
        let mut applied = fixture_history("applied", &item, CURRENT_LEDGER_VERSION);
        applied.decision = item.decision;
        applied.actor = batch.final_approved_by.clone();
        applied.approval_id = Some(format!("approval-sha256-{}", "d".repeat(64)));
        applied.approval_action = Some("apply".to_string());
        applied.approval_subject_digest = batch.final_approval_subject_digest.clone();
        applied.reason = item.human_reason.clone();
        applied.occurred_at = batch.applied_at.clone().unwrap();
        applied.review_digest = Some(digest);
        applied.human_revision = Some(item.human_revision);
        let batches = BTreeMap::from([(batch.id.clone(), batch)]);
        let error =
            validate_ledger_links(&batches, &items, &[created, human, applied]).unwrap_err();
        assert!(error.to_string().contains("inconsistent applied history"));
    }

    #[test]
    fn anchored_review_lazily_migrates_only_touched_v2_items_and_reattests_same_choice() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(&crate::config::ProfileConfig {
            name: "test".to_string(),
            root: temporary.path().to_path_buf(),
            storage: crate::config::StorageMode::Local,
        });
        workspace.ensure_layout().unwrap();

        let mut first = fixture_item(LEGACY_LEDGER_VERSION, 'a');
        let mut second = fixture_item(LEGACY_LEDGER_VERSION, 'b');
        second.conflict_id = "conflict-3333333333333333".to_string();
        second.evidence_hash = "evidence-4444444444444444".to_string();
        second.memory_ids = vec!["memory-c".to_string(), "memory-d".to_string()];
        second.body_refs = vec![
            "memory-c=body-cccccccccccccccc".to_string(),
            "memory-d=body-dddddddddddddddd".to_string(),
        ];
        second.provenance_refs = vec![
            "memory-c=provenance-cccccccccccccccc".to_string(),
            "memory-d=provenance-dddddddddddddddd".to_string(),
        ];
        let mut batch = fixture_batch(LEGACY_LEDGER_VERSION);
        batch.conflict_ids = vec![first.conflict_id.clone(), second.conflict_id.clone()];
        ensure_batch_layout(&workspace, &batch.id).unwrap();
        write_new_regular(
            &batch_manifest_path(&workspace, &batch.id).unwrap(),
            &render_batch(&batch),
            "test batch",
        )
        .unwrap();
        for item in [&first, &second] {
            write_new_regular(
                &batch_item_path(&workspace, &batch.id, &item.conflict_id).unwrap(),
                &render_item(item),
                "test item",
            )
            .unwrap();
            let mut unreviewed = item.clone();
            unreviewed.decision = None;
            unreviewed.human_reason = None;
            unreviewed.human_decided_by = None;
            unreviewed.human_decided_at = None;
            unreviewed.human_revision = 0;
            let mut created = HistoryEvent::from_item("created", &unreviewed, Some("rem"), None);
            created.occurred_at = batch.created_at.clone();
            write_history_event(&workspace, &created).unwrap();
            let mut human = HistoryEvent::from_item(
                "human-decided",
                item,
                item.human_decided_by.as_deref(),
                item.human_reason.as_deref(),
            );
            human.occurred_at = item.human_decided_at.clone().unwrap();
            write_history_event(&workspace, &human).unwrap();
        }

        let mut decision = HumanDecisionInput {
            conflict_id: first.conflict_id.clone(),
            expected_recommendation_revision: 0,
            expected_human_revision: 1,
            decision: ConflictDecision::KeepBoth,
            keep: None,
            effective_at: None,
            reason: Some("because".to_string()),
        };
        let subject = review_approval_subject_digest(
            &batch,
            &[first.clone(), second.clone()],
            &[decision.clone()],
            "batch-review",
            "alice",
        )
        .unwrap();
        let first_proof = format!("approval-sha256-{}", "a".repeat(64));
        assert_eq!(
            save_human_decisions_anchored(
                &workspace,
                &batch.id,
                "alice",
                &[decision.clone()],
                &first_proof,
                "batch-review",
                subject,
                20,
            )
            .unwrap(),
            1
        );
        batch = load_batch(&workspace, &batch.id).unwrap();
        let items = load_batch_items(&workspace, &batch).unwrap();
        first = items
            .iter()
            .find(|item| item.conflict_id == first.conflict_id)
            .unwrap()
            .clone();
        let untouched = items
            .iter()
            .find(|item| item.conflict_id == second.conflict_id)
            .unwrap();
        assert_eq!(batch.ledger_version, CURRENT_LEDGER_VERSION);
        assert_eq!(first.ledger_version, CURRENT_LEDGER_VERSION);
        assert_eq!(first.human_revision, 2);
        assert_eq!(untouched.ledger_version, LEGACY_LEDGER_VERSION);
        assert_eq!(
            untouched.approval_status(),
            ApprovalAnchorStatus::LegacyUnanchored
        );
        let current_conflicts = vec![fixture_conflict(&first), fixture_conflict(untouched)];
        let unready = plan_batch(&workspace, &batch.id, &current_conflicts).unwrap_err();
        assert!(unready.to_string().contains("no anchored human decision"));

        decision.expected_human_revision = 2;
        let second_subject = review_approval_subject_digest(
            &batch,
            &items,
            &[decision.clone()],
            "batch-review",
            "alice",
        )
        .unwrap();
        let second_proof = format!("approval-sha256-{}", "b".repeat(64));
        assert_eq!(
            save_human_decisions_anchored(
                &workspace,
                &batch.id,
                "alice",
                &[decision],
                &second_proof,
                "batch-review",
                second_subject,
                21,
            )
            .unwrap(),
            1
        );
        let migrated = load_batch_items(&workspace, &batch).unwrap();
        let reattested = migrated
            .iter()
            .find(|item| item.conflict_id == first.conflict_id)
            .unwrap();
        assert_eq!(reattested.human_revision, 3);
        assert_eq!(
            reattested.human_approval_id.as_deref(),
            Some(second_proof.as_str())
        );
        let links = expected_approval_links(&workspace).unwrap();
        assert_eq!(links.len(), 2);
        assert!(
            links.iter().all(|link| {
                link.kind == ProofKind::ConflictReview && link.subject_id == batch.id
            })
        );
        assert!(
            links
                .iter()
                .any(|link| { link.proof_id == first_proof && link.subject_digest == subject })
        );
        assert!(links.iter().any(|link| {
            link.proof_id == second_proof && link.subject_digest == second_subject
        }));
    }

    #[test]
    fn review_proof_cannot_be_attached_to_an_unsigned_item_in_the_same_batch() {
        let mut first = fixture_item(CURRENT_LEDGER_VERSION, 'a');
        first.decision = None;
        first.keep = None;
        first.effective_at = None;
        first.human_reason = None;
        first.human_decided_by = None;
        first.human_approval_id = None;
        first.human_approval_action = None;
        first.human_approval_subject_digest = None;
        first.human_decided_at = None;
        first.human_revision = 0;
        let mut second = first.clone();
        second.conflict_id = "conflict-3333333333333333".to_string();
        second.evidence_hash = "evidence-4444444444444444".to_string();
        second.memory_ids = vec!["memory-c".to_string(), "memory-d".to_string()];
        second.body_refs = vec![
            "memory-c=body-cccccccccccccccc".to_string(),
            "memory-d=body-dddddddddddddddd".to_string(),
        ];
        second.provenance_refs = vec![
            "memory-c=provenance-cccccccccccccccc".to_string(),
            "memory-d=provenance-dddddddddddddddd".to_string(),
        ];
        let mut batch = fixture_batch(CURRENT_LEDGER_VERSION);
        batch.conflict_ids = vec![first.conflict_id.clone(), second.conflict_id.clone()];
        let decision = HumanDecisionInput {
            conflict_id: first.conflict_id.clone(),
            expected_recommendation_revision: 0,
            expected_human_revision: 0,
            decision: ConflictDecision::KeepBoth,
            keep: None,
            effective_at: None,
            reason: Some("because".to_string()),
        };
        let subject = review_approval_subject_digest(
            &batch,
            &[first.clone(), second.clone()],
            std::slice::from_ref(&decision),
            "batch-review",
            "alice",
        )
        .unwrap();
        let proof_id = format!("approval-sha256-{}", "a".repeat(64));

        let created_first = fixture_history("created", &first, CURRENT_LEDGER_VERSION);
        let created_second = fixture_history("created", &second, CURRENT_LEDGER_VERSION);
        let mut reviewed_first = first.clone();
        reviewed_first.decision = Some(decision.decision);
        reviewed_first.human_reason = decision.reason.clone();
        reviewed_first.human_decided_by = Some("alice".to_string());
        reviewed_first.human_approval_id = Some(proof_id.clone());
        reviewed_first.human_approval_action = Some("batch-review".to_string());
        reviewed_first.human_approval_subject_digest = Some(hex_digest(&subject));
        reviewed_first.human_decided_at = Some("10".to_string());
        reviewed_first.human_revision = 1;
        let reviewed_history =
            fixture_history("human-decided", &reviewed_first, CURRENT_LEDGER_VERSION);

        let batches = BTreeMap::from([(batch.id.clone(), batch.clone())]);
        let valid_items = BTreeMap::from([
            (
                (batch.id.clone(), reviewed_first.conflict_id.clone()),
                reviewed_first.clone(),
            ),
            (
                (batch.id.clone(), second.conflict_id.clone()),
                second.clone(),
            ),
        ]);
        validate_ledger_links(
            &batches,
            &valid_items,
            &[
                created_first.clone(),
                created_second.clone(),
                reviewed_history.clone(),
            ],
        )
        .unwrap();

        let mut forged_second = second;
        forged_second.decision = Some(ConflictDecision::KeepBoth);
        forged_second.human_reason = Some("because".to_string());
        forged_second.human_decided_by = Some("alice".to_string());
        forged_second.human_approval_id = Some(proof_id);
        forged_second.human_approval_action = Some("batch-review".to_string());
        forged_second.human_approval_subject_digest = Some(hex_digest(&subject));
        forged_second.human_decided_at = Some("10".to_string());
        forged_second.human_revision = 1;
        let forged_history =
            fixture_history("human-decided", &forged_second, CURRENT_LEDGER_VERSION);
        let forged_items = BTreeMap::from([
            (
                (batch.id.clone(), reviewed_first.conflict_id.clone()),
                reviewed_first,
            ),
            (
                (batch.id.clone(), forged_second.conflict_id.clone()),
                forged_second,
            ),
        ]);
        let error = validate_ledger_links(
            &batches,
            &forged_items,
            &[
                created_first,
                created_second,
                reviewed_history,
                forged_history,
            ],
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not match its exact human-decision history set"),
            "{error:?}"
        );
    }

    #[test]
    fn stale_apply_subject_cannot_be_rebound_to_a_new_review_digest() {
        let mut item = fixture_item(CURRENT_LEDGER_VERSION, 'a');
        let mut batch = fixture_batch(CURRENT_LEDGER_VERSION);
        let created = fixture_history("created", &item, CURRENT_LEDGER_VERSION);
        item.decision = None;
        item.human_reason = None;
        item.human_decided_by = None;
        item.human_approval_id = None;
        item.human_approval_action = None;
        item.human_approval_subject_digest = None;
        item.human_decided_at = None;
        item.human_revision = 0;
        let decision = HumanDecisionInput {
            conflict_id: item.conflict_id.clone(),
            expected_recommendation_revision: 0,
            expected_human_revision: 0,
            decision: ConflictDecision::KeepBoth,
            keep: None,
            effective_at: None,
            reason: Some("because".to_string()),
        };
        let review_subject = review_approval_subject_digest(
            &batch,
            std::slice::from_ref(&item),
            std::slice::from_ref(&decision),
            "batch-review",
            "alice",
        )
        .unwrap();
        item.decision = Some(ConflictDecision::KeepBoth);
        item.human_reason = decision.reason;
        item.human_decided_by = Some("alice".to_string());
        item.human_approval_id = Some(format!("approval-sha256-{}", "a".repeat(64)));
        item.human_approval_action = Some("batch-review".to_string());
        item.human_approval_subject_digest = Some(hex_digest(&review_subject));
        item.human_decided_at = Some("10".to_string());
        item.human_revision = 1;
        let human = fixture_history("human-decided", &item, CURRENT_LEDGER_VERSION);

        let review_digest = review_digest_items(&batch, &[&item]);
        batch.state = BatchState::Applied;
        batch.approved_digest = Some(review_digest.clone());
        batch.final_approved_by = Some("approver".to_string());
        batch.final_approval_id = Some(format!("approval-sha256-{}", "b".repeat(64)));
        let stale_subject = apply_subject_digest_from_parts(
            &batch.id,
            &format!("review-sha256-{}", "f".repeat(64)),
            "approver",
            vec![(
                item.conflict_id.clone(),
                item.human_approval_id.clone().unwrap(),
            )],
        )
        .unwrap();
        batch.final_approval_subject_digest = Some(hex_digest(&stale_subject));
        batch.applied_at = Some("11".to_string());
        let mut applied = fixture_history("applied", &item, CURRENT_LEDGER_VERSION);
        applied.decision = item.decision;
        applied.actor = batch.final_approved_by.clone();
        applied.approval_id = batch.final_approval_id.clone();
        applied.approval_action = Some("apply".to_string());
        applied.approval_subject_digest = batch.final_approval_subject_digest.clone();
        applied.reason = item.human_reason.clone();
        applied.occurred_at = batch.applied_at.clone().unwrap();
        applied.review_digest = Some(review_digest);
        applied.human_revision = Some(item.human_revision);
        let batches = BTreeMap::from([(batch.id.clone(), batch)]);
        let items = BTreeMap::from([((item.batch_id.clone(), item.conflict_id.clone()), item)]);
        let error =
            validate_ledger_links(&batches, &items, &[created, human, applied]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("approval subject does not match its exact frozen review"),
            "{error:?}"
        );
    }

    #[test]
    fn applied_v2_links_remain_valid_and_legacy_unanchored() {
        let mut batch = fixture_batch(LEGACY_LEDGER_VERSION);
        let item = fixture_item(LEGACY_LEDGER_VERSION, 'a');
        let digest = review_digest_items(&batch, &[&item]);
        batch.state = BatchState::Applied;
        batch.approved_digest = Some(digest.clone());
        batch.final_approved_by = Some("legacy-approver".to_string());
        batch.applied_at = Some("11".to_string());
        let created = fixture_history("created", &item, LEGACY_LEDGER_VERSION);
        let human = fixture_history("human-decided", &item, LEGACY_LEDGER_VERSION);
        let mut applied = fixture_history("applied", &item, LEGACY_LEDGER_VERSION);
        applied.decision = item.decision;
        applied.actor = batch.final_approved_by.clone();
        applied.reason = item.human_reason.clone();
        applied.occurred_at = batch.applied_at.clone().unwrap();
        applied.review_digest = Some(digest);
        applied.human_revision = Some(item.human_revision);
        let batches = BTreeMap::from([(batch.id.clone(), batch.clone())]);
        let items = BTreeMap::from([((item.batch_id.clone(), item.conflict_id.clone()), item)]);
        validate_ledger_links(&batches, &items, &[created, human, applied]).unwrap();
        assert_eq!(
            batch.approval_status(),
            ApprovalAnchorStatus::LegacyUnanchored
        );

        let temporary = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(&crate::config::ProfileConfig {
            name: "test".to_string(),
            root: temporary.path().to_path_buf(),
            storage: crate::config::StorageMode::Local,
        });
        workspace.ensure_layout().unwrap();
        ensure_batch_layout(&workspace, &batch.id).unwrap();
        let item = items.values().next().unwrap();
        write_new_regular(
            &batch_manifest_path(&workspace, &batch.id).unwrap(),
            &render_batch(&batch),
            "test batch",
        )
        .unwrap();
        write_new_regular(
            &batch_item_path(&workspace, &batch.id, &item.conflict_id).unwrap(),
            &render_item(item),
            "test item",
        )
        .unwrap();
        let mut unreviewed = item.clone();
        unreviewed.decision = None;
        unreviewed.human_reason = None;
        unreviewed.human_decided_by = None;
        unreviewed.human_decided_at = None;
        unreviewed.human_revision = 0;
        let mut created = HistoryEvent::from_item("created", &unreviewed, Some("rem"), None);
        created.occurred_at = batch.created_at.clone();
        write_history_event(&workspace, &created).unwrap();
        let mut human = HistoryEvent::from_item(
            "human-decided",
            item,
            item.human_decided_by.as_deref(),
            item.human_reason.as_deref(),
        );
        human.occurred_at = item.human_decided_at.clone().unwrap();
        write_history_event(&workspace, &human).unwrap();
        let mut applied = HistoryEvent::from_item(
            "applied",
            item,
            batch.final_approved_by.as_deref(),
            item.human_reason.as_deref(),
        );
        applied.occurred_at = batch.applied_at.clone().unwrap();
        applied.review_digest = batch.approved_digest.clone();
        write_history_event(&workspace, &applied).unwrap();
        assert_eq!(
            applied_v2_batch_ids(&workspace).unwrap(),
            vec![batch.id.clone()]
        );
        assert!(expected_approval_links(&workspace).unwrap().is_empty());
    }

    #[test]
    fn recommendation_manifest_rejects_human_fields() {
        let raw = r#"
version = 1
batch_id = "batch-0000000000000000"
recommended_by = "agent"

[[recommendations]]
conflict_id = "conflict-0000000000000000"
evidence_hash = "evidence-0000000000000000"
decision = "keep-both"
human_decided_by = "forged"
"#;
        let error = toml::from_str::<RecommendationManifest>(raw).unwrap_err();
        assert!(error.to_string().contains("unknown field"));
    }

    #[test]
    fn blank_human_choice_never_accepts_a_recommendation() {
        let item = ConflictBatchItem {
            ledger_version: CURRENT_LEDGER_VERSION,
            batch_id: "batch-0000000000000000".to_string(),
            conflict_id: "conflict-0000000000000000".to_string(),
            evidence_hash: "evidence-0000000000000000".to_string(),
            kind: ConflictKind::ExactActiveDuplicate,
            risk: Risk::Normal,
            recommended_risk: Some(Risk::Uncertain),
            memory_ids: vec!["a".to_string(), "b".to_string()],
            fact_ids: Vec::new(),
            body_refs: Vec::new(),
            provenance_refs: Vec::new(),
            fact_refs: Vec::new(),
            recommended_decision: Some(ConflictDecision::KeepBoth),
            recommended_keep: None,
            recommended_at: None,
            recommendation_reason: None,
            recommended_by: Some("agent".to_string()),
            recommendation_at: Some("1".to_string()),
            recommendation_revision: 1,
            decision: None,
            keep: None,
            effective_at: None,
            human_reason: None,
            human_decided_by: None,
            human_approval_id: None,
            human_approval_action: None,
            human_approval_subject_digest: None,
            human_decided_at: None,
            human_revision: 0,
        };
        assert!(parse_human_choice(&item, "").is_err());
        assert_eq!(item.review_risk(), Risk::Uncertain);
        assert_eq!(
            parse_human_choice(&item, "recommend")
                .unwrap()
                .unwrap()
                .decision,
            ConflictDecision::KeepBoth
        );
    }
}
