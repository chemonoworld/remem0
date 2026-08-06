use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs, io,
    path::{Path, PathBuf},
    process::Command,
    str::FromStr,
};

use color_eyre::eyre::{Result, WrapErr, eyre};
use serde::Deserialize;

use crate::{
    conflict::{Conflict, ConflictKind, ConflictStatus, DecisionDiagnostic},
    frontmatter::{self, FieldValue},
    memory::{self, Memory},
    semantic::{self, SemanticExtraction, SemanticFact},
    workspace::{self, Workspace},
};

const LEDGER_VERSION: &str = "2";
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
    pub id: String,
    pub state: BatchState,
    pub created_at: String,
    pub conflict_ids: Vec<String>,
    pub approved_digest: Option<String>,
    pub final_approved_by: Option<String>,
    pub applied_at: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConflictBatchItem {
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
}

#[derive(Clone, Debug)]
pub struct BatchStatus {
    pub batch: ConflictBatch,
    pub items: Vec<BatchItemStatus>,
    pub ready: bool,
    pub digest: Option<String>,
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
}

#[derive(Clone, Debug)]
struct StructuredHistory {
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
    let id = semantic::strong_id("batch", &canonical);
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
        id: id.clone(),
        state: BatchState::Draft,
        created_at: semantic::now_unix_seconds().to_string(),
        conflict_ids: items.iter().map(|item| item.conflict_id.clone()).collect(),
        approved_digest: None,
        final_approved_by: None,
        applied_at: None,
    };

    ensure_batch_layout(workspace, &id)?;
    let manifest_path = batch_manifest_path(workspace, &id)?;
    if manifest_path.exists() {
        let existing = load_batch(workspace, &id)?;
        if existing.conflict_ids == batch.conflict_ids {
            let items = load_batch_items(workspace, &existing)?;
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

    write_new_regular(&manifest_path, &render_batch(&batch), "conflict batch")?;
    for item in &items {
        let path = batch_item_path(workspace, &id, &item.conflict_id)?;
        write_new_regular(&path, &render_item(item), "conflict batch item")?;
        let mut event = HistoryEvent::from_item("created", item, Some("rem"), None);
        event.occurred_at = batch.created_at.clone();
        write_history_event(workspace, &event)?;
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
        event.occurred_at = item
            .recommendation_at
            .clone()
            .ok_or_else(|| eyre!("recommendation timestamp is missing"))?;
        write_history_event(workspace, &event)?;
    }
    Ok(changed.len())
}

pub fn save_human_decisions(
    workspace: &Workspace,
    batch_id: &str,
    reviewer: &str,
    decisions: &[HumanDecisionInput],
) -> Result<usize> {
    validate_actor(reviewer, "reviewer")?;
    let batch = load_batch(workspace, batch_id)?;
    ensure_draft(&batch)?;
    let mut items = load_batch_items(workspace, &batch)?;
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

    let decided_at = semantic::now_unix_seconds().to_string();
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
                && item.human_decided_by.as_deref() == Some(reviewer);
            if unchanged {
                continue;
            }
        }
        item.decision = Some(decision.decision);
        item.keep = keep;
        item.effective_at = effective_at;
        item.human_reason = decision.reason;
        item.human_decided_by = Some(reviewer.to_string());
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
                BatchItemStatus {
                    conflict_id: item.conflict_id,
                    evidence_hash: item.evidence_hash,
                    state: ItemState::Applied,
                    decision: item.decision,
                    risk,
                }
            })
            .collect::<Vec<_>>();
        sort_batch_statuses(&mut statuses);
        return Ok(BatchStatus {
            digest: batch.approved_digest.clone(),
            ready: false,
            items: statuses,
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

pub fn mark_batch_applied(workspace: &Workspace, plan: &BatchPlan, approver: &str) -> Result<()> {
    validate_actor(approver, "approver")?;
    let applied_at = semantic::now_unix_seconds().to_string();
    for planned in &plan.items {
        let mut event = HistoryEvent::from_item(
            "applied",
            &planned.item,
            Some(approver),
            planned.item.human_reason.as_deref(),
        );
        event.occurred_at = applied_at.clone();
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
            fs::remove_file(&source).wrap_err_with(|| {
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

pub fn ensure_not_protected(workspace: &Workspace, memory_id: &str) -> Result<()> {
    validate_history_append_only(workspace)?;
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
    let mut canonical = format!("version:{LEDGER_VERSION}\nbatch:{}", batch.id);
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
    if !root.exists() {
        return Ok(expected);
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

fn parse_history_record(
    workspace: &Workspace,
    path: &Path,
    raw: &str,
    fields: &frontmatter::Frontmatter,
) -> Result<StructuredHistory> {
    validate_fields(
        fields,
        &[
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
        ],
    )?;
    require_value(fields, "record_type", "conflict-history")?;
    require_value(fields, "version", LEDGER_VERSION)?;
    let event = required_scalar(fields, "event")?;
    if !matches!(
        event.as_str(),
        "created" | "recommended" | "human-decided" | "applied"
    ) {
        return Err(eyre!("unknown conflict history event {event:?}"));
    }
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
            let mut digest_items = ordered_items;
            digest_items.sort_by(|left, right| left.conflict_id.cmp(&right.conflict_id));
            let digest = review_digest_items(batch, &digest_items);
            if batch.approved_digest.as_deref() != Some(digest.as_str()) {
                return Err(eyre!(
                    "applied conflict batch {} review digest does not match its frozen decisions",
                    batch.id
                ));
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
                        && history.review_digest.is_none()
                        && history.recommendation_revision.is_none()
                        && history.human_revision.is_none()
                        && history.occurred_at == batch.created_at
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
                    || history.reason != item.human_reason
                    || history.review_digest.as_deref() != Some(digest)
                    || Some(history.occurred_at.as_str()) != batch.applied_at.as_deref()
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
    Ok(())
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
    let revisions = Command::new("git")
        .arg("-C")
        .arg(workspace.root())
        .args(["rev-list", "--all"])
        .output()?;
    if !revisions.status.success() {
        return Err(eyre!(
            "failed to enumerate Git history for conflict ledger validation"
        ));
    }
    let revisions =
        String::from_utf8(revisions.stdout).wrap_err("Git revision output is not valid UTF-8")?;
    let mut historical = BTreeMap::<String, Vec<u8>>::new();
    for revision in revisions.lines().filter(|revision| !revision.is_empty()) {
        let listed = Command::new("git")
            .arg("-C")
            .arg(workspace.root())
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
            let shown = Command::new("git")
                .arg("-C")
                .arg(workspace.root())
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
        let path = workspace.root().join(&relative);
        let working = fs::read(&path).wrap_err_with(|| {
            format!("tracked conflict history {relative} cannot be removed or replaced")
        })?;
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
    format!(
        "{}\n# Conflict Batch {}\n",
        frontmatter::render_frontmatter(&[
            (
                "record_type",
                FieldValue::Scalar("conflict-batch".to_string())
            ),
            ("version", FieldValue::Scalar(LEDGER_VERSION.to_string())),
            ("batch_id", FieldValue::Scalar(batch.id.clone())),
            ("state", FieldValue::Scalar(batch.state.label().to_string())),
            ("created_at", FieldValue::Scalar(batch.created_at.clone())),
            ("conflict_ids", FieldValue::List(batch.conflict_ids.clone())),
            ("approved_digest", optional_scalar(&batch.approved_digest)),
            (
                "final_approved_by",
                optional_scalar(&batch.final_approved_by)
            ),
            ("applied_at", optional_scalar(&batch.applied_at)),
        ])
        .trim_end(),
        batch.id
    )
}

fn parse_batch(path: &Path, raw: &str) -> Result<ConflictBatch> {
    let (fields, _) = frontmatter::split_document(raw)?;
    validate_fields(
        &fields,
        &[
            "record_type",
            "version",
            "batch_id",
            "state",
            "created_at",
            "conflict_ids",
            "approved_digest",
            "final_approved_by",
            "applied_at",
        ],
    )?;
    require_value(&fields, "record_type", "conflict-batch")?;
    require_value(&fields, "version", LEDGER_VERSION)?;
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
    let applied_at = frontmatter::get_optional_scalar(&fields, "applied_at")?;
    match state {
        BatchState::Draft
            if approved_digest.is_none() && final_approved_by.is_none() && applied_at.is_none() => {
        }
        BatchState::Applied
            if approved_digest.is_some() && final_approved_by.is_some() && applied_at.is_some() =>
        {
            validate_actor(final_approved_by.as_deref().unwrap(), "final_approved_by")?;
            parse_i64(applied_at.as_deref().unwrap())?;
        }
        _ => return Err(eyre!("conflict batch state metadata is incomplete")),
    }
    Ok(ConflictBatch {
        id,
        state,
        created_at,
        conflict_ids,
        approved_digest,
        final_approved_by,
        applied_at,
    })
}

fn render_item(item: &ConflictBatchItem) -> String {
    format!(
        "{}\n# Conflict Batch Item {}\n",
        frontmatter::render_frontmatter(&[
            (
                "record_type",
                FieldValue::Scalar("conflict-batch-item".to_string())
            ),
            ("version", FieldValue::Scalar(LEDGER_VERSION.to_string())),
            ("batch_id", FieldValue::Scalar(item.batch_id.clone())),
            ("conflict_id", FieldValue::Scalar(item.conflict_id.clone())),
            (
                "evidence_hash",
                FieldValue::Scalar(item.evidence_hash.clone())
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
                FieldValue::List(item.provenance_refs.clone())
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
                optional_scalar(&item.recommendation_at)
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
        ])
        .trim_end(),
        item.conflict_id
    )
}

fn parse_item(path: &Path, raw: &str) -> Result<ConflictBatchItem> {
    let (fields, _) = frontmatter::split_document(raw)?;
    validate_fields(
        &fields,
        &[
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
        ],
    )?;
    require_value(&fields, "record_type", "conflict-batch-item")?;
    require_value(&fields, "version", LEDGER_VERSION)?;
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
    let human_decided_at = frontmatter::get_optional_scalar(&fields, "human_decided_at")?;
    let human_revision = required_revision(&fields, "human_revision")?;
    validate_optional_review_group(
        decision.is_some(),
        human_decided_by.as_deref(),
        human_decided_at.as_deref(),
        "human decision",
    )?;
    if decision.is_some() != (human_revision > 0) {
        return Err(eyre!(
            "human decision and human_revision must be present together"
        ));
    }
    validate_optional_reason(recommendation_reason.as_deref(), "recommendation reason")?;
    validate_optional_reason(human_reason.as_deref(), "human reason")?;
    let item = ConflictBatchItem {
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
    format!(
        "{}\n# Conflict History: {}\n",
        frontmatter::render_frontmatter(&[
            (
                "record_type",
                FieldValue::Scalar("conflict-history".to_string())
            ),
            ("version", FieldValue::Scalar(LEDGER_VERSION.to_string())),
            ("event", FieldValue::Scalar(event.event.clone())),
            ("batch_id", FieldValue::Scalar(event.batch_id.clone())),
            ("conflict_id", FieldValue::Scalar(event.conflict_id.clone())),
            (
                "evidence_hash",
                FieldValue::Scalar(event.evidence_hash.clone())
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
            ("human_revision", optional_revision(event.human_revision),),
        ])
        .trim_end(),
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
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .wrap_err_with(|| format!("failed to create {label} {}", path.display()))?;
    use std::io::Write;
    file.write_all(raw.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn write_existing_regular(path: &Path, raw: &str, label: &str) -> Result<()> {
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
        .write(true)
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
    use std::io::{Seek as _, Write as _};
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(raw.as_bytes())?;
    file.sync_all()
        .wrap_err_with(|| format!("failed to write {label} {}", path.display()))
}

fn write_new_or_identical(path: &Path, raw: &str, label: &str) -> Result<bool> {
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
