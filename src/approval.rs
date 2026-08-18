//! Hardware-backed approval and append-only trust records.
//!
//! The approval protocol deliberately has two distinct boundaries:
//! [`ExternalSigner`] output is untrusted transport data, while
//! [`verify_sshsig`] is the in-process cryptographic authority. The configured
//! signer and provider still run with the caller's OS permissions and must be
//! trusted host components; this is not a sandbox boundary. Trust is rooted
//! only in the immutable records below `approvals/`; command-line configuration
//! is never consulted when deciding which key is authoritative.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::{
    fd::{AsRawFd, FromRawFd, OwnedFd},
    unix::{
        ffi::OsStrExt,
        fs::{OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
};

use base64ct::{Base64, Encoding};
use color_eyre::eyre::{Result, WrapErr, eyre};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use ssh_key::{Algorithm, HashAlg, PublicKey, SshSig, public::KeyData};

use crate::transaction::{self, TransactionPathEntry};

pub const SK_APPLICATION: &str = "ssh:rem-human-approval-v1";
pub const REQUIRED_SK_FLAGS: u8 = 0x01 | 0x04;

const CHALLENGE_VERSION: u32 = 1;
const RECORD_VERSION: u32 = 1;
const CHALLENGE_DOMAIN: &[u8] = b"rem.approval.challenge";
const ANCHOR_DOMAIN: &[u8] = b"rem.approval.anchor";
const POLICY_PROVIDER: &str = "openssh-security-key";
const POLICY_NAMESPACE_SCHEME: &str = "purpose-specific-v1";
const POLICY_HASH: &str = "sha512";
const APPROVALS_DIR: &str = "approvals";
const ANCHORS_DIR: &str = "anchors";
const PROOFS_DIR: &str = "proofs";
const VAULT_FILE: &str = "vault.toml";
const MAX_RECORD_BYTES: usize = 1024 * 1024;
const MAX_SIGNATURE_BYTES: usize = 64 * 1024;
const MAX_PUBLIC_KEY_BYTES: usize = 16 * 1024;
const MAX_FIELD_BYTES: usize = 64 * 1024;
const MAX_LEGACY_BATCHES: usize = 4096;
const MAX_LEGACY_BATCH_BYTES: usize = 512 * 1024;
const MAX_GRANDFATHERED_PROOFS: usize = 8192;
const MAX_SIGNER_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChallengePurpose {
    ConflictBatch,
    TrustEnrollment,
    TrustRotation,
}

impl ChallengePurpose {
    fn canonical(self) -> &'static str {
        match self {
            Self::ConflictBatch => "conflict-batch",
            Self::TrustEnrollment => "trust-enrollment",
            Self::TrustRotation => "trust-rotation",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChallengeAction {
    Review,
    Apply,
    Accept,
    Resolve,
    Enroll,
    RotateAuthorize,
    RotatePossess,
}

impl ChallengeAction {
    fn canonical(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Apply => "apply",
            Self::Accept => "accept",
            Self::Resolve => "resolve",
            Self::Enroll => "enroll",
            Self::RotateAuthorize => "rotate-authorize",
            Self::RotatePossess => "rotate-possess",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrustBinding {
    pub vault_id: String,
    pub anchor_id: String,
    pub trust_epoch: u64,
    pub legacy_applied_batch_ids: Vec<String>,
}

impl TrustBinding {
    pub fn new(
        vault_id: impl Into<String>,
        anchor_id: impl Into<String>,
        trust_epoch: u64,
        legacy_applied_batch_ids: Vec<String>,
    ) -> Result<Self> {
        let binding = Self {
            vault_id: vault_id.into(),
            anchor_id: anchor_id.into(),
            trust_epoch,
            legacy_applied_batch_ids,
        };
        validate_vault_id(&binding.vault_id)?;
        validate_anchor_id(&binding.anchor_id)?;
        validate_legacy_batch_ids(&binding.legacy_applied_batch_ids)?;
        Ok(binding)
    }
}

pub fn generate_vault_id() -> Result<String> {
    let mut random = [0u8; 32];
    getrandom::fill(&mut random).map_err(|err| eyre!("CSPRNG failure: {err}"))?;
    Ok(format!("vault-sha256-{}", hex_encode(&random)))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalChallenge {
    pub version: u32,
    pub purpose: ChallengePurpose,
    pub action: ChallengeAction,
    pub vault_id: String,
    pub anchor_id: String,
    pub trust_epoch: u64,
    pub issued_at: i64,
    pub subject_id: String,
    pub subject_digest: [u8; 32],
    pub nonce: [u8; 32],
    pub legacy_applied_batch_ids: Vec<String>,
}

impl ApprovalChallenge {
    pub fn review(
        binding: &TrustBinding,
        subject_id: impl Into<String>,
        subject_digest: [u8; 32],
    ) -> Result<Self> {
        Self::fresh(
            ChallengePurpose::ConflictBatch,
            ChallengeAction::Review,
            binding,
            subject_id.into(),
            subject_digest,
        )
    }

    pub fn apply(
        binding: &TrustBinding,
        subject_id: impl Into<String>,
        subject_digest: [u8; 32],
    ) -> Result<Self> {
        Self::fresh(
            ChallengePurpose::ConflictBatch,
            ChallengeAction::Apply,
            binding,
            subject_id.into(),
            subject_digest,
        )
    }

    pub fn accept(
        binding: &TrustBinding,
        subject_id: impl Into<String>,
        subject_digest: [u8; 32],
    ) -> Result<Self> {
        Self::fresh(
            ChallengePurpose::ConflictBatch,
            ChallengeAction::Accept,
            binding,
            subject_id.into(),
            subject_digest,
        )
    }

    pub fn resolve(
        binding: &TrustBinding,
        subject_id: impl Into<String>,
        subject_digest: [u8; 32],
    ) -> Result<Self> {
        Self::fresh(
            ChallengePurpose::ConflictBatch,
            ChallengeAction::Resolve,
            binding,
            subject_id.into(),
            subject_digest,
        )
    }

    pub fn enrollment(core: &AnchorCore) -> Result<Self> {
        let binding = core.binding()?;
        Self::fresh(
            ChallengePurpose::TrustEnrollment,
            ChallengeAction::Enroll,
            &binding,
            core.anchor_id()?,
            core.subject_digest()?,
        )
    }

    pub fn rotation_authorization(core: &AnchorCore) -> Result<Self> {
        let binding = core.binding()?;
        Self::fresh(
            ChallengePurpose::TrustRotation,
            ChallengeAction::RotateAuthorize,
            &binding,
            core.anchor_id()?,
            core.subject_digest()?,
        )
    }

    pub fn rotation_possession(core: &AnchorCore) -> Result<Self> {
        let binding = core.binding()?;
        Self::fresh(
            ChallengePurpose::TrustRotation,
            ChallengeAction::RotatePossess,
            &binding,
            core.anchor_id()?,
            core.subject_digest()?,
        )
    }

    fn fresh(
        purpose: ChallengePurpose,
        action: ChallengeAction,
        binding: &TrustBinding,
        subject_id: String,
        subject_digest: [u8; 32],
    ) -> Result<Self> {
        // The timestamp is fixed before the nonce and, critically, before any
        // external signer interaction.  Callers must persist this signed value
        // rather than sampling a post-approval clock.
        let issued_at = unix_seconds_now()?;
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).map_err(|err| eyre!("CSPRNG failure: {err}"))?;
        Self::with_issued_at_and_nonce(
            purpose,
            action,
            binding,
            subject_id,
            subject_digest,
            issued_at,
            nonce,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_issued_at_and_nonce(
        purpose: ChallengePurpose,
        action: ChallengeAction,
        binding: &TrustBinding,
        subject_id: impl Into<String>,
        subject_digest: [u8; 32],
        issued_at: i64,
        nonce: [u8; 32],
    ) -> Result<Self> {
        validate_purpose_action(purpose, action)?;
        validate_vault_id(&binding.vault_id)?;
        validate_anchor_id(&binding.anchor_id)?;
        validate_legacy_batch_ids(&binding.legacy_applied_batch_ids)?;
        let subject_id = subject_id.into();
        validate_single_line(&subject_id, "approval subject id", MAX_FIELD_BYTES)?;
        if issued_at < 0 {
            return Err(eyre!(
                "approval issued_at must be non-negative Unix seconds"
            ));
        }
        if nonce.iter().all(|byte| *byte == 0) {
            return Err(eyre!("approval nonce must not be all zero"));
        }
        Ok(Self {
            version: CHALLENGE_VERSION,
            purpose,
            action,
            vault_id: binding.vault_id.clone(),
            anchor_id: binding.anchor_id.clone(),
            trust_epoch: binding.trust_epoch,
            issued_at,
            subject_id,
            subject_digest,
            nonce,
            legacy_applied_batch_ids: binding.legacy_applied_batch_ids.clone(),
        })
    }

    pub fn namespace(&self) -> &'static str {
        match (self.purpose, self.action) {
            (ChallengePurpose::ConflictBatch, ChallengeAction::Review) => "rem-conflict-review-v1",
            (ChallengePurpose::ConflictBatch, ChallengeAction::Apply) => "rem-conflict-apply-v1",
            (ChallengePurpose::ConflictBatch, ChallengeAction::Accept) => "rem-conflict-accept-v1",
            (ChallengePurpose::ConflictBatch, ChallengeAction::Resolve) => {
                "rem-conflict-resolve-v1"
            }
            (ChallengePurpose::TrustEnrollment, ChallengeAction::Enroll) => "rem-trust-enroll-v1",
            (ChallengePurpose::TrustRotation, ChallengeAction::RotateAuthorize) => {
                "rem-trust-rotate-authorize-v1"
            }
            (ChallengePurpose::TrustRotation, ChallengeAction::RotatePossess) => {
                "rem-trust-rotate-possess-v1"
            }
            _ => "rem-invalid-approval-v1",
        }
    }

    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        if self.version != CHALLENGE_VERSION {
            return Err(eyre!(
                "unsupported approval challenge version {}",
                self.version
            ));
        }
        validate_purpose_action(self.purpose, self.action)?;
        validate_vault_id(&self.vault_id)?;
        validate_anchor_id(&self.anchor_id)?;
        validate_single_line(&self.subject_id, "approval subject id", MAX_FIELD_BYTES)?;
        validate_legacy_batch_ids(&self.legacy_applied_batch_ids)?;
        if self.issued_at < 0 {
            return Err(eyre!(
                "approval issued_at must be non-negative Unix seconds"
            ));
        }
        if self.nonce.iter().all(|byte| *byte == 0) {
            return Err(eyre!("approval nonce must not be all zero"));
        }

        let mut out = Vec::with_capacity(512);
        put_field(&mut out, CHALLENGE_DOMAIN)?;
        put_field(&mut out, &self.version.to_be_bytes())?;
        put_field(&mut out, self.purpose.canonical().as_bytes())?;
        put_field(&mut out, self.action.canonical().as_bytes())?;
        put_field(&mut out, self.namespace().as_bytes())?;
        put_field(&mut out, self.vault_id.as_bytes())?;
        put_field(&mut out, self.anchor_id.as_bytes())?;
        put_field(&mut out, &self.trust_epoch.to_be_bytes())?;
        put_field(&mut out, &self.issued_at.to_be_bytes())?;
        put_field(&mut out, self.subject_id.as_bytes())?;
        put_field(&mut out, b"sha256")?;
        put_field(&mut out, &self.subject_digest)?;
        put_field(&mut out, &self.nonce)?;
        put_field(
            &mut out,
            &(self.legacy_applied_batch_ids.len() as u32).to_be_bytes(),
        )?;
        for batch_id in &self.legacy_applied_batch_ids {
            put_field(&mut out, batch_id.as_bytes())?;
        }
        Ok(out)
    }

    #[allow(dead_code)] // Stable integration API; this binary does not consume it yet.
    pub fn digest(&self) -> Result<[u8; 32]> {
        Ok(Sha256::digest(self.canonical_bytes()?).into())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AnchorPolicy {
    pub provider: String,
    pub sk_application: String,
    pub namespace_scheme: String,
    pub sshsig_hash: String,
    pub required_sk_flags: u8,
}

impl AnchorPolicy {
    pub fn current() -> Self {
        Self {
            provider: POLICY_PROVIDER.to_string(),
            sk_application: SK_APPLICATION.to_string(),
            namespace_scheme: POLICY_NAMESPACE_SCHEME.to_string(),
            sshsig_hash: POLICY_HASH.to_string(),
            required_sk_flags: REQUIRED_SK_FLAGS,
        }
    }

    fn validate_current(&self) -> Result<()> {
        if self != &Self::current() {
            return Err(eyre!(
                "anchor requests an unsupported or downgraded approval policy"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AnchorCore {
    pub version: u32,
    pub vault_id: String,
    pub epoch: u64,
    pub previous_anchor_id: Option<String>,
    pub public_key: String,
    pub policy: AnchorPolicy,
    pub legacy_applied_batch_ids: Vec<String>,
    pub grandfathered_operation_proof_ids: Vec<String>,
}

impl AnchorCore {
    pub fn genesis(
        vault_id: impl Into<String>,
        pinned_sk_public_key: &str,
        legacy_applied_batch_ids: Vec<String>,
    ) -> Result<Self> {
        let core = Self {
            version: RECORD_VERSION,
            vault_id: vault_id.into(),
            epoch: 0,
            previous_anchor_id: None,
            public_key: canonical_pinned_key(pinned_sk_public_key)?,
            policy: AnchorPolicy::current(),
            legacy_applied_batch_ids,
            grandfathered_operation_proof_ids: Vec::new(),
        };
        core.validate()?;
        Ok(core)
    }

    pub fn rotation(previous: &ValidatedTrust, new_pinned_sk_public_key: &str) -> Result<Self> {
        let previous_anchor = previous.tip();
        previous_anchor.validate_core_identity()?;
        let epoch = previous_anchor
            .core
            .epoch
            .checked_add(1)
            .ok_or_else(|| eyre!("approval trust epoch overflow"))?;
        let core = Self {
            version: RECORD_VERSION,
            vault_id: previous_anchor.core.vault_id.clone(),
            epoch,
            previous_anchor_id: Some(previous_anchor.anchor_id.clone()),
            public_key: canonical_pinned_key(new_pinned_sk_public_key)?,
            policy: AnchorPolicy::current(),
            legacy_applied_batch_ids: previous_anchor.core.legacy_applied_batch_ids.clone(),
            grandfathered_operation_proof_ids: previous
                .proofs
                .iter()
                .filter(|(_, proof)| {
                    proof.kind.is_operation() && proof.signer_anchor_id == previous_anchor.anchor_id
                })
                .map(|(id, _)| id.clone())
                .chain(
                    previous_anchor
                        .core
                        .grandfathered_operation_proof_ids
                        .iter()
                        .cloned(),
                )
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        };
        core.validate()?;
        Ok(core)
    }

    pub fn binding(&self) -> Result<TrustBinding> {
        TrustBinding::new(
            self.vault_id.clone(),
            self.anchor_id()?,
            self.epoch,
            self.legacy_applied_batch_ids.clone(),
        )
    }

    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let public_key = parse_pinned_key(&self.public_key)?;
        let key_bytes = public_key
            .to_bytes()
            .wrap_err("failed to encode pinned approval key")?;
        let mut out = Vec::with_capacity(512);
        put_field(&mut out, ANCHOR_DOMAIN)?;
        put_field(&mut out, &self.version.to_be_bytes())?;
        put_field(&mut out, self.vault_id.as_bytes())?;
        put_field(&mut out, &self.epoch.to_be_bytes())?;
        put_optional_field(&mut out, self.previous_anchor_id.as_deref())?;
        put_field(&mut out, &key_bytes)?;
        put_field(&mut out, self.policy.provider.as_bytes())?;
        put_field(&mut out, self.policy.sk_application.as_bytes())?;
        put_field(&mut out, self.policy.namespace_scheme.as_bytes())?;
        put_field(&mut out, self.policy.sshsig_hash.as_bytes())?;
        put_field(&mut out, &[self.policy.required_sk_flags])?;
        put_field(
            &mut out,
            &(self.legacy_applied_batch_ids.len() as u32).to_be_bytes(),
        )?;
        for batch_id in &self.legacy_applied_batch_ids {
            put_field(&mut out, batch_id.as_bytes())?;
        }
        put_field(
            &mut out,
            &(self.grandfathered_operation_proof_ids.len() as u32).to_be_bytes(),
        )?;
        for proof_id in &self.grandfathered_operation_proof_ids {
            put_field(&mut out, proof_id.as_bytes())?;
        }
        Ok(out)
    }

    pub fn anchor_id(&self) -> Result<String> {
        Ok(content_id("anchor", &self.canonical_bytes()?))
    }

    pub fn subject_digest(&self) -> Result<[u8; 32]> {
        Ok(Sha256::digest(self.canonical_bytes()?).into())
    }

    fn validate(&self) -> Result<()> {
        if self.version != RECORD_VERSION {
            return Err(eyre!("unsupported anchor core version {}", self.version));
        }
        validate_vault_id(&self.vault_id)?;
        match (self.epoch, self.previous_anchor_id.as_deref()) {
            (0, None) => {}
            (0, Some(_)) => return Err(eyre!("genesis anchor must not have a predecessor")),
            (_, None) => return Err(eyre!("non-genesis anchor is missing its predecessor")),
            (_, Some(previous)) => validate_anchor_id(previous)?,
        }
        let canonical = canonical_pinned_key(&self.public_key)?;
        if canonical != self.public_key {
            return Err(eyre!("anchor public key is not in canonical OpenSSH form"));
        }
        self.policy.validate_current()?;
        validate_legacy_batch_ids(&self.legacy_applied_batch_ids)?;
        validate_grandfathered_proof_ids(&self.grandfathered_operation_proof_ids)?;
        if self.epoch == 0 && !self.grandfathered_operation_proof_ids.is_empty() {
            return Err(eyre!(
                "genesis anchor cannot grandfather pre-existing operation proofs"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProofKind {
    ConflictReview,
    ConflictApply,
    ConflictAccept,
    ConflictResolve,
    EnrollmentPossession,
    RotationAuthorization,
    RotationPossession,
}

impl ProofKind {
    fn expected(self) -> (ChallengePurpose, ChallengeAction) {
        match self {
            Self::ConflictReview => (ChallengePurpose::ConflictBatch, ChallengeAction::Review),
            Self::ConflictApply => (ChallengePurpose::ConflictBatch, ChallengeAction::Apply),
            Self::ConflictAccept => (ChallengePurpose::ConflictBatch, ChallengeAction::Accept),
            Self::ConflictResolve => (ChallengePurpose::ConflictBatch, ChallengeAction::Resolve),
            Self::EnrollmentPossession => {
                (ChallengePurpose::TrustEnrollment, ChallengeAction::Enroll)
            }
            Self::RotationAuthorization => (
                ChallengePurpose::TrustRotation,
                ChallengeAction::RotateAuthorize,
            ),
            Self::RotationPossession => (
                ChallengePurpose::TrustRotation,
                ChallengeAction::RotatePossess,
            ),
        }
    }

    fn from_challenge(challenge: &ApprovalChallenge) -> Result<Self> {
        match (challenge.purpose, challenge.action) {
            (ChallengePurpose::ConflictBatch, ChallengeAction::Review) => Ok(Self::ConflictReview),
            (ChallengePurpose::ConflictBatch, ChallengeAction::Apply) => Ok(Self::ConflictApply),
            (ChallengePurpose::ConflictBatch, ChallengeAction::Accept) => Ok(Self::ConflictAccept),
            (ChallengePurpose::ConflictBatch, ChallengeAction::Resolve) => {
                Ok(Self::ConflictResolve)
            }
            (ChallengePurpose::TrustEnrollment, ChallengeAction::Enroll) => {
                Ok(Self::EnrollmentPossession)
            }
            (ChallengePurpose::TrustRotation, ChallengeAction::RotateAuthorize) => {
                Ok(Self::RotationAuthorization)
            }
            (ChallengePurpose::TrustRotation, ChallengeAction::RotatePossess) => {
                Ok(Self::RotationPossession)
            }
            _ => Err(eyre!("invalid approval purpose/action combination")),
        }
    }

    fn is_operation(self) -> bool {
        matches!(
            self,
            Self::ConflictReview
                | Self::ConflictApply
                | Self::ConflictAccept
                | Self::ConflictResolve
        )
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProofRecord {
    pub version: u32,
    pub kind: ProofKind,
    pub challenge_version: u32,
    pub purpose: ChallengePurpose,
    pub action: ChallengeAction,
    pub vault_id: String,
    pub anchor_id: String,
    pub trust_epoch: u64,
    pub issued_at: i64,
    pub subject_id: String,
    pub subject_digest: String,
    pub nonce: String,
    pub legacy_applied_batch_ids: Vec<String>,
    pub challenge: String,
    pub signer_anchor_id: String,
    pub signer_public_key: String,
    pub namespace: String,
    pub hash_algorithm: String,
    pub flags: u8,
    pub counter: u32,
    pub signature: String,
}

impl ProofRecord {
    pub fn new(
        kind: ProofKind,
        challenge: &ApprovalChallenge,
        signer_anchor_id: impl Into<String>,
        pinned_sk_public_key: &str,
        signature_pem: &[u8],
    ) -> Result<Self> {
        if kind != ProofKind::from_challenge(challenge)? {
            return Err(eyre!("proof kind does not match approval challenge"));
        }
        let signer_anchor_id = signer_anchor_id.into();
        validate_anchor_id(&signer_anchor_id)?;
        let signer_public_key = canonical_pinned_key(pinned_sk_public_key)?;
        let verified = verify_sshsig(&signer_public_key, challenge, signature_pem)?;
        let parsed = parse_sshsig_bounded(signature_pem)?;
        let signature = canonical_sshsig_pem(&parsed)?;
        let canonical_challenge = challenge.canonical_bytes()?;
        let record = Self {
            version: RECORD_VERSION,
            kind,
            challenge_version: challenge.version,
            purpose: challenge.purpose,
            action: challenge.action,
            vault_id: challenge.vault_id.clone(),
            anchor_id: challenge.anchor_id.clone(),
            trust_epoch: challenge.trust_epoch,
            issued_at: challenge.issued_at,
            subject_id: challenge.subject_id.clone(),
            subject_digest: hex_encode(&challenge.subject_digest),
            nonce: hex_encode(&challenge.nonce),
            legacy_applied_batch_ids: challenge.legacy_applied_batch_ids.clone(),
            challenge: hex_encode(&canonical_challenge),
            signer_anchor_id,
            signer_public_key,
            namespace: challenge.namespace().to_string(),
            hash_algorithm: POLICY_HASH.to_string(),
            flags: verified.flags,
            counter: verified.counter,
            signature,
        };
        record.validate_self()?;
        Ok(record)
    }

    pub fn challenge(&self) -> Result<ApprovalChallenge> {
        let subject_digest = decode_array_32(&self.subject_digest, "proof subject digest")?;
        let nonce = decode_array_32(&self.nonce, "proof nonce")?;
        let binding = TrustBinding::new(
            self.vault_id.clone(),
            self.anchor_id.clone(),
            self.trust_epoch,
            self.legacy_applied_batch_ids.clone(),
        )?;
        let challenge = ApprovalChallenge::with_issued_at_and_nonce(
            self.purpose,
            self.action,
            &binding,
            self.subject_id.clone(),
            subject_digest,
            self.issued_at,
            nonce,
        )?;
        if challenge.version != self.challenge_version {
            return Err(eyre!(
                "proof challenge version does not match reconstructed challenge"
            ));
        }
        let persisted = hex_decode(&self.challenge, "persisted challenge")?;
        if persisted != challenge.canonical_bytes()? {
            return Err(eyre!(
                "persisted proof challenge is not canonical or was altered"
            ));
        }
        Ok(challenge)
    }

    pub fn id(&self) -> Result<String> {
        Ok(content_id("approval", &canonical_toml(self)?))
    }

    pub fn canonical_toml(&self) -> Result<Vec<u8>> {
        canonical_toml(self)
    }

    pub fn validate_self(&self) -> Result<VerifiedSshSig> {
        if self.version != RECORD_VERSION {
            return Err(eyre!("unsupported approval proof version {}", self.version));
        }
        if self.kind.expected() != (self.purpose, self.action) {
            return Err(eyre!("proof kind does not match purpose/action"));
        }
        validate_anchor_id(&self.signer_anchor_id)?;
        if self.namespace != self.challenge()?.namespace() {
            return Err(eyre!("proof SSHSIG namespace field is inconsistent"));
        }
        if self.hash_algorithm != POLICY_HASH {
            return Err(eyre!("proof uses an unsupported SSHSIG hash algorithm"));
        }
        let canonical_key = canonical_pinned_key(&self.signer_public_key)?;
        if canonical_key != self.signer_public_key {
            return Err(eyre!("proof signer key is not canonical"));
        }
        let challenge = self.challenge()?;
        let verified = verify_sshsig(
            &self.signer_public_key,
            &challenge,
            self.signature.as_bytes(),
        )?;
        if verified.flags != self.flags || verified.counter != self.counter {
            return Err(eyre!(
                "persisted SK flags/counter do not match the signature"
            ));
        }
        Ok(verified)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerifiedSshSig {
    pub flags: u8,
    pub counter: u32,
}

pub fn verify_sshsig(
    pinned_sk_public_key: &str,
    challenge: &ApprovalChallenge,
    signature_pem: &[u8],
) -> Result<VerifiedSshSig> {
    let public_key = parse_pinned_key(pinned_sk_public_key)?;
    let signature = parse_sshsig_bounded(signature_pem)?;
    if signature.version() != SshSig::VERSION {
        return Err(eyre!("unsupported SSHSIG version {}", signature.version()));
    }
    if signature.namespace() != challenge.namespace() {
        return Err(eyre!("SSHSIG namespace does not match approval purpose"));
    }
    if !signature.reserved().is_empty() {
        return Err(eyre!("SSHSIG reserved field must be empty"));
    }
    if signature.hash_alg() != HashAlg::Sha512 {
        return Err(eyre!("SSHSIG must use SHA-512"));
    }
    let expected_algorithm = public_key.algorithm();
    if signature.algorithm() != expected_algorithm {
        return Err(eyre!("SSHSIG algorithm does not match the pinned key"));
    }
    if signature.public_key() != public_key.key_data() {
        return Err(eyre!("SSHSIG embedded public key is not the pinned key"));
    }
    let bytes = signature.signature_bytes();
    if bytes.len() < 5 {
        return Err(eyre!("security-key signature trailer is truncated"));
    }
    let trailer = &bytes[bytes.len() - 5..];
    let flags = trailer[0];
    let counter = u32::from_be_bytes(trailer[1..].try_into().expect("five-byte trailer"));
    if flags & REQUIRED_SK_FLAGS != REQUIRED_SK_FLAGS {
        return Err(eyre!(
            "security-key signature lacks required user-presence and user-verification flags"
        ));
    }
    public_key
        .verify(
            challenge.namespace(),
            &challenge.canonical_bytes()?,
            &signature,
        )
        .wrap_err("SSHSIG cryptographic verification failed")?;
    Ok(VerifiedSshSig { flags, counter })
}

fn parse_sshsig_bounded(signature_pem: &[u8]) -> Result<SshSig> {
    if signature_pem.is_empty() || signature_pem.len() > MAX_SIGNATURE_BYTES {
        return Err(eyre!(
            "SSHSIG is empty or exceeds the {} byte limit",
            MAX_SIGNATURE_BYTES
        ));
    }
    SshSig::from_pem(signature_pem).wrap_err("malformed OpenSSH SSHSIG")
}

fn canonical_sshsig_pem(signature: &SshSig) -> Result<String> {
    if signature.version() != SshSig::VERSION
        || !signature.reserved().is_empty()
        || !matches!(
            signature.algorithm(),
            Algorithm::SkEd25519 | Algorithm::SkEcdsaSha2NistP256
        )
    {
        return Err(eyre!("cannot canonicalize unsupported SSHSIG policy"));
    }
    let public_key = PublicKey::new(signature.public_key().clone(), "")
        .to_bytes()
        .wrap_err("failed to encode SSHSIG embedded key")?;
    let raw_signature = signature.signature_bytes();
    let split = raw_signature
        .len()
        .checked_sub(5)
        .ok_or_else(|| eyre!("security-key signature trailer is truncated"))?;
    let mut inner = Vec::new();
    put_ssh_wire_string(&mut inner, signature.algorithm().as_str().as_bytes())?;
    put_ssh_wire_string(&mut inner, &raw_signature[..split])?;
    inner.extend_from_slice(&raw_signature[split..]);

    let mut binary = b"SSHSIG".to_vec();
    binary.extend_from_slice(&SshSig::VERSION.to_be_bytes());
    put_ssh_wire_string(&mut binary, &public_key)?;
    put_ssh_wire_string(&mut binary, signature.namespace().as_bytes())?;
    put_ssh_wire_string(&mut binary, signature.reserved())?;
    put_ssh_wire_string(&mut binary, signature.hash_alg().as_str().as_bytes())?;
    put_ssh_wire_string(&mut binary, &inner)?;

    let base64 = Base64::encode_string(&binary);
    let mut pem = String::from("-----BEGIN SSH SIGNATURE-----\n");
    for line in base64.as_bytes().chunks(70) {
        pem.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        pem.push('\n');
    }
    pem.push_str("-----END SSH SIGNATURE-----\n");
    if pem.len() > MAX_SIGNATURE_BYTES {
        return Err(eyre!("canonical SSHSIG exceeds its size limit"));
    }
    Ok(pem)
}

fn put_ssh_wire_string(target: &mut Vec<u8>, value: &[u8]) -> Result<()> {
    let len = u32::try_from(value.len()).map_err(|_| eyre!("SSHSIG field is oversized"))?;
    target.extend_from_slice(&len.to_be_bytes());
    target.extend_from_slice(value);
    Ok(())
}

fn parse_pinned_key(encoded: &str) -> Result<PublicKey> {
    if encoded.is_empty() || encoded.len() > MAX_PUBLIC_KEY_BYTES {
        return Err(eyre!("pinned public key is empty or oversized"));
    }
    let key = PublicKey::from_openssh(encoded).wrap_err("invalid pinned OpenSSH public key")?;
    match key.key_data() {
        KeyData::SkEd25519(sk) if sk.application() == SK_APPLICATION => {}
        KeyData::SkEcdsaSha2NistP256(sk) if sk.application() == SK_APPLICATION => {}
        KeyData::SkEd25519(_) | KeyData::SkEcdsaSha2NistP256(_) => {
            return Err(eyre!(
                "pinned security key has the wrong FIDO application; expected {SK_APPLICATION}"
            ));
        }
        _ => {
            return Err(eyre!(
                "approval key must be sk-ssh-ed25519@openssh.com or sk-ecdsa-sha2-nistp256@openssh.com"
            ));
        }
    }
    match key.algorithm() {
        Algorithm::SkEd25519 | Algorithm::SkEcdsaSha2NistP256 => Ok(key),
        _ => Err(eyre!("certificates and non-SK approval keys are forbidden")),
    }
}

fn canonical_pinned_key(encoded: &str) -> Result<String> {
    let key = parse_pinned_key(encoded)?;
    PublicKey::new(key.key_data().clone(), "")
        .to_openssh()
        .wrap_err("failed to canonicalize pinned public key")
}

pub fn read_pinned_public_key(path: &Path) -> Result<String> {
    validate_external_regular(path, "approval public key", false)?;
    let bytes = read_absolute_regular_bounded(path, MAX_PUBLIC_KEY_BYTES)?;
    let encoded = std::str::from_utf8(&bytes).wrap_err("approval public key is not UTF-8")?;
    canonical_pinned_key(encoded)
}

pub fn public_key_fingerprint(canonical_public_key: &str) -> Result<String> {
    let key = parse_pinned_key(canonical_public_key)?;
    Ok(key.fingerprint(HashAlg::Sha256).to_string())
}

#[derive(Clone, Debug)]
pub struct ExternalSigner {
    binary: PathBuf,
    key_path: PathBuf,
    sk_provider: Option<PathBuf>,
    timeout: Duration,
}

impl ExternalSigner {
    pub fn new(
        binary: impl Into<PathBuf>,
        key_path: impl Into<PathBuf>,
        timeout: Duration,
    ) -> Result<Self> {
        let signer = Self {
            binary: binary.into(),
            key_path: key_path.into(),
            sk_provider: None,
            timeout,
        };
        signer.validate_paths()?;
        Ok(signer)
    }

    pub fn with_sk_provider(mut self, provider: impl Into<PathBuf>) -> Result<Self> {
        let provider = provider.into();
        validate_external_regular(&provider, "security-key provider", false)?;
        self.sk_provider = Some(provider);
        Ok(self)
    }

    pub fn sign(&self, vault_root: &Path, challenge: &ApprovalChallenge) -> Result<Vec<u8>> {
        match transaction::transaction_path_entry(vault_root)? {
            TransactionPathEntry::Live => {}
            _ => {
                return Err(eyre!(
                    "external approval signing must run before entering the vault transaction lock"
                ));
            }
        }
        self.validate_paths()?;
        let challenge_bytes = challenge.canonical_bytes()?;
        let temporary = tempfile::Builder::new()
            .prefix("rem-approval-")
            .tempdir()
            .wrap_err("failed to create private signer temporary directory")?;
        let input_path = temporary.path().join("challenge");
        let signature_path = input_path.with_extension("sig");
        write_private_new(&input_path, &challenge_bytes)?;

        let mut command = Command::new(&self.binary);
        command
            .env_clear()
            .env("LC_ALL", "C")
            .current_dir(temporary.path())
            .arg("-Y")
            .arg("sign")
            .arg("-f")
            .arg(&self.key_path)
            .arg("-n")
            .arg(challenge.namespace())
            .arg("-O")
            .arg("hashalg=sha512");
        if let Some(provider) = &self.sk_provider {
            command.arg("-w").arg(provider);
        }
        command
            .arg(&input_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            command.process_group(0);
            // SAFETY: setrlimit is an async-signal-safe syscall and the
            // closure performs no allocation. It runs after fork and before
            // exec, bounding any signer-created output file (including .sig).
            unsafe {
                command.pre_exec(|| {
                    let file_limit = libc::rlimit {
                        rlim_cur: MAX_SIGNATURE_BYTES as libc::rlim_t,
                        rlim_max: MAX_SIGNATURE_BYTES as libc::rlim_t,
                    };
                    if libc::setrlimit(libc::RLIMIT_FSIZE, &file_limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let core_limit = libc::rlimit {
                        rlim_cur: 0,
                        rlim_max: 0,
                    };
                    if libc::setrlimit(libc::RLIMIT_CORE, &core_limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let mut child = command
            .spawn()
            .wrap_err_with(|| format!("failed to start signer {}", self.binary.display()))?;
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child
                .try_wait()
                .wrap_err("failed to poll external signer")?
            {
                break status;
            }
            if fs::symlink_metadata(&signature_path)
                .is_ok_and(|metadata| metadata.len() > MAX_SIGNATURE_BYTES as u64)
            {
                kill_signer_process_group(&mut child);
                let _ = child.wait();
                return Err(eyre!("external signer produced an oversized .sig file"));
            }
            if started.elapsed() >= self.timeout {
                kill_signer_process_group(&mut child);
                let _ = child.wait();
                return Err(eyre!(
                    "external signer exceeded its {:?} timeout and was killed",
                    self.timeout
                ));
            }
            thread::sleep(Duration::from_millis(10));
        };
        if !status.success() {
            return Err(eyre!("external signer failed with status {status}"));
        }
        read_absolute_regular_bounded(&signature_path, MAX_SIGNATURE_BYTES)
            .wrap_err("external signer did not produce a valid bounded .sig file")
    }

    pub fn sign_and_verify(
        &self,
        vault_root: &Path,
        challenge: &ApprovalChallenge,
        pinned_sk_public_key: &str,
    ) -> Result<(Vec<u8>, VerifiedSshSig)> {
        let signature = self.sign(vault_root, challenge)?;
        let verified = verify_sshsig(pinned_sk_public_key, challenge, &signature)?;
        Ok((signature, verified))
    }

    fn validate_paths(&self) -> Result<()> {
        validate_external_regular(&self.binary, "signer binary", true)?;
        validate_external_regular(&self.key_path, "signer key", false)?;
        if self.timeout.is_zero() || self.timeout > MAX_SIGNER_TIMEOUT {
            return Err(eyre!(
                "signer timeout must be between 1ns and {:?}",
                MAX_SIGNER_TIMEOUT
            ));
        }
        if let Some(provider) = &self.sk_provider {
            validate_external_regular(provider, "security-key provider", false)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AnchorRecord {
    pub version: u32,
    pub anchor_id: String,
    pub core: AnchorCore,
    pub possession_proof_id: String,
    pub authorization_proof_id: Option<String>,
}

impl AnchorRecord {
    pub fn enrollment(core: AnchorCore, possession_proof_id: impl Into<String>) -> Result<Self> {
        if core.epoch != 0 || core.previous_anchor_id.is_some() {
            return Err(eyre!("enrollment requires a genesis anchor core"));
        }
        let record = Self {
            version: RECORD_VERSION,
            anchor_id: core.anchor_id()?,
            core,
            possession_proof_id: possession_proof_id.into(),
            authorization_proof_id: None,
        };
        record.validate_core_identity()?;
        Ok(record)
    }

    pub fn rotation(
        core: AnchorCore,
        authorization_proof_id: impl Into<String>,
        possession_proof_id: impl Into<String>,
    ) -> Result<Self> {
        if core.epoch == 0 || core.previous_anchor_id.is_none() {
            return Err(eyre!("rotation requires a non-genesis anchor core"));
        }
        let record = Self {
            version: RECORD_VERSION,
            anchor_id: core.anchor_id()?,
            core,
            possession_proof_id: possession_proof_id.into(),
            authorization_proof_id: Some(authorization_proof_id.into()),
        };
        record.validate_core_identity()?;
        Ok(record)
    }

    pub fn canonical_toml(&self) -> Result<Vec<u8>> {
        canonical_toml(self)
    }

    fn validate_core_identity(&self) -> Result<()> {
        if self.version != RECORD_VERSION {
            return Err(eyre!("unsupported anchor record version {}", self.version));
        }
        self.core.validate()?;
        if self.anchor_id != self.core.anchor_id()? {
            return Err(eyre!("anchor id does not match its canonical core"));
        }
        validate_proof_id(&self.possession_proof_id)?;
        match (self.core.epoch, self.authorization_proof_id.as_deref()) {
            (0, None) => Ok(()),
            (0, Some(_)) => Err(eyre!("genesis anchor must not have an authorization proof")),
            (_, Some(id)) => validate_proof_id(id),
            (_, None) => Err(eyre!(
                "rotated anchor is missing its old-key authorization proof"
            )),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VaultRecord {
    pub version: u32,
    pub vault_id: String,
    pub genesis_anchor_id: String,
    pub legacy_applied_batch_ids: Vec<String>,
}

impl VaultRecord {
    pub fn new(genesis: &AnchorCore) -> Result<Self> {
        if genesis.epoch != 0 || genesis.previous_anchor_id.is_some() {
            return Err(eyre!("vault record requires a genesis anchor"));
        }
        genesis.validate()?;
        Ok(Self {
            version: RECORD_VERSION,
            vault_id: genesis.vault_id.clone(),
            genesis_anchor_id: genesis.anchor_id()?,
            legacy_applied_batch_ids: genesis.legacy_applied_batch_ids.clone(),
        })
    }

    pub fn canonical_toml(&self) -> Result<Vec<u8>> {
        self.validate()?;
        canonical_toml(self)
    }

    fn validate(&self) -> Result<()> {
        if self.version != RECORD_VERSION {
            return Err(eyre!("unsupported approval vault version {}", self.version));
        }
        validate_vault_id(&self.vault_id)?;
        validate_anchor_id(&self.genesis_anchor_id)?;
        validate_legacy_batch_ids(&self.legacy_applied_batch_ids)
    }
}

fn unix_seconds_now() -> Result<i64> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .wrap_err("system clock is before the Unix epoch")?
        .as_secs();
    i64::try_from(seconds).map_err(|_| eyre!("system clock exceeds signed Unix seconds"))
}

fn validate_purpose_action(purpose: ChallengePurpose, action: ChallengeAction) -> Result<()> {
    match (purpose, action) {
        (ChallengePurpose::ConflictBatch, ChallengeAction::Review)
        | (ChallengePurpose::ConflictBatch, ChallengeAction::Apply)
        | (ChallengePurpose::ConflictBatch, ChallengeAction::Accept)
        | (ChallengePurpose::ConflictBatch, ChallengeAction::Resolve)
        | (ChallengePurpose::TrustEnrollment, ChallengeAction::Enroll)
        | (ChallengePurpose::TrustRotation, ChallengeAction::RotateAuthorize)
        | (ChallengePurpose::TrustRotation, ChallengeAction::RotatePossess) => Ok(()),
        _ => Err(eyre!("invalid approval purpose/action combination")),
    }
}

fn validate_vault_id(value: &str) -> Result<()> {
    validate_single_line(value, "vault id", 256)?;
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
    {
        return Err(eyre!("vault id contains unsupported characters"));
    }
    Ok(())
}

fn validate_single_line(value: &str, label: &str, max: usize) -> Result<()> {
    if value.is_empty() || value.len() > max || value.chars().any(char::is_control) {
        return Err(eyre!("{label} must be a non-empty bounded single line"));
    }
    Ok(())
}

fn validate_anchor_id(value: &str) -> Result<()> {
    validate_content_id(value, "anchor")
}

fn validate_proof_id(value: &str) -> Result<()> {
    validate_content_id(value, "approval")
}

fn validate_content_id(value: &str, prefix: &str) -> Result<()> {
    let expected = format!("{prefix}-sha256-");
    let Some(digest) = value.strip_prefix(&expected) else {
        return Err(eyre!("id must begin with {expected}"));
    };
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(eyre!(
            "{prefix} id digest must be exactly 64 lowercase hexadecimal digits"
        ));
    }
    Ok(())
}

fn validate_legacy_batch_ids(ids: &[String]) -> Result<()> {
    if ids.len() > MAX_LEGACY_BATCHES {
        return Err(eyre!("legacy applied batch allowlist is oversized"));
    }
    let total_bytes = ids.iter().try_fold(0usize, |total, id| {
        total
            .checked_add(id.len())
            .ok_or_else(|| eyre!("legacy applied batch allowlist size overflow"))
    })?;
    if total_bytes > MAX_LEGACY_BATCH_BYTES {
        return Err(eyre!(
            "legacy applied batch allowlist byte size is oversized"
        ));
    }
    let mut previous: Option<&str> = None;
    for id in ids {
        validate_conflict_batch_id(id)?;
        if previous.is_some_and(|prior| prior >= id.as_str()) {
            return Err(eyre!(
                "legacy applied batch allowlist must be strictly sorted with no duplicates"
            ));
        }
        previous = Some(id);
    }
    Ok(())
}

fn validate_grandfathered_proof_ids(ids: &[String]) -> Result<()> {
    if ids.len() > MAX_GRANDFATHERED_PROOFS {
        return Err(eyre!("grandfathered operation-proof set is oversized"));
    }
    let mut previous: Option<&str> = None;
    for id in ids {
        validate_proof_id(id)?;
        if previous.is_some_and(|prior| prior >= id.as_str()) {
            return Err(eyre!(
                "grandfathered operation-proof IDs must be strictly sorted and unique"
            ));
        }
        previous = Some(id);
    }
    Ok(())
}

fn validate_conflict_batch_id(value: &str) -> Result<()> {
    let Some(hash) = value.strip_prefix("batch-") else {
        return Err(eyre!("legacy applied batch id has an invalid prefix"));
    };
    let legacy = hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    let full = hash.strip_prefix("sha256-").is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    });
    if !legacy && !full {
        return Err(eyre!("legacy applied batch id has an invalid digest"));
    }
    Ok(())
}

fn put_field(out: &mut Vec<u8>, value: &[u8]) -> Result<()> {
    let len = u32::try_from(value.len()).map_err(|_| eyre!("canonical field is oversized"))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(value);
    Ok(())
}

fn put_optional_field(out: &mut Vec<u8>, value: Option<&str>) -> Result<()> {
    match value {
        Some(value) => {
            put_field(out, &[1])?;
            put_field(out, value.as_bytes())
        }
        None => put_field(out, &[0]),
    }
}

fn canonical_toml<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let encoded = toml::to_string(value).wrap_err("failed to serialize approval record")?;
    if encoded.len() > MAX_RECORD_BYTES {
        return Err(eyre!(
            "approval record exceeds the {} byte limit",
            MAX_RECORD_BYTES
        ));
    }
    Ok(encoded.into_bytes())
}

fn content_id(prefix: &str, value: &[u8]) -> String {
    format!("{prefix}-sha256-{}", hex_encode(&Sha256::digest(value)))
}

fn hex_encode(value: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(value.len() * 2);
    for byte in value {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

fn hex_decode(value: &str, label: &str) -> Result<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return Err(eyre!("{label} has odd-length hexadecimal encoding"));
    }
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let high = hex_nibble(pair[0]).ok_or_else(|| eyre!("{label} is not lowercase hex"))?;
            let low = hex_nibble(pair[1]).ok_or_else(|| eyre!("{label} is not lowercase hex"))?;
            Ok((high << 4) | low)
        })
        .collect()
}

fn hex_nibble(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        _ => None,
    }
}

fn decode_array_32(value: &str, label: &str) -> Result<[u8; 32]> {
    let decoded = hex_decode(value, label)?;
    decoded
        .try_into()
        .map_err(|_| eyre!("{label} must encode exactly 32 bytes"))
}

fn validate_external_regular(path: &Path, label: &str, executable: bool) -> Result<()> {
    if !path.is_absolute() {
        return Err(eyre!("{label} path must be absolute"));
    }
    let metadata = fs::symlink_metadata(path)
        .wrap_err_with(|| format!("failed to inspect {label} {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(eyre!("{label} must be a regular non-symlink file"));
    }
    #[cfg(unix)]
    if executable && metadata.permissions().mode() & 0o111 == 0 {
        return Err(eyre!("{label} is not executable"));
    }
    Ok(())
}

fn create_private_new(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true).read(true);
    #[cfg(unix)]
    options.mode(0o600);
    options
        .open(path)
        .wrap_err_with(|| format!("failed to create private temporary file {}", path.display()))
}

fn write_private_new(path: &Path, contents: &[u8]) -> Result<()> {
    let mut file = create_private_new(path)?;
    file.write_all(contents)
        .and_then(|_| file.sync_all())
        .wrap_err_with(|| format!("failed to write private temporary file {}", path.display()))
}

fn read_absolute_regular_bounded(path: &Path, max: usize) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)
        .wrap_err_with(|| format!("failed to inspect {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(eyre!(
            "{} must be a regular non-symlink file",
            path.display()
        ));
    }
    if metadata.len() > max as u64 {
        return Err(eyre!("{} exceeds its {} byte limit", path.display(), max));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut file = options
        .open(path)
        .wrap_err_with(|| format!("failed to open {}", path.display()))?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    Read::by_ref(&mut file)
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .wrap_err_with(|| format!("failed to read {}", path.display()))?;
    if bytes.len() > max {
        return Err(eyre!("{} exceeds its {} byte limit", path.display(), max));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn kill_signer_process_group(child: &mut std::process::Child) {
    let process_group = i32::try_from(child.id()).ok().and_then(i32::checked_neg);
    if let Some(process_group) = process_group {
        // SAFETY: the signer was placed into a process group whose id is its
        // child PID. A negative pid targets only that group.
        unsafe {
            libc::kill(process_group, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn kill_signer_process_group(child: &mut std::process::Child) {
    let _ = child.kill();
}

#[derive(Clone, Debug)]
pub struct ValidatedTrust {
    pub vault: VaultRecord,
    anchors: Vec<AnchorRecord>,
    proofs: BTreeMap<String, ProofRecord>,
}

impl ValidatedTrust {
    pub fn tip(&self) -> &AnchorRecord {
        self.anchors
            .last()
            .expect("validated trust always contains genesis")
    }

    pub fn binding(&self) -> Result<TrustBinding> {
        self.tip().core.binding()
    }

    pub fn anchors(&self) -> &[AnchorRecord] {
        &self.anchors
    }

    #[allow(dead_code)] // Stable integration API; callers may inspect historical authorities.
    pub fn anchor(&self, anchor_id: &str) -> Option<&AnchorRecord> {
        self.anchors
            .iter()
            .find(|anchor| anchor.anchor_id == anchor_id)
    }

    pub fn proof(&self, proof_id: &str) -> Option<&ProofRecord> {
        self.proofs.get(proof_id)
    }

    pub fn proofs(&self) -> &BTreeMap<String, ProofRecord> {
        &self.proofs
    }

    pub fn legacy_applied_batch_ids(&self) -> &[String] {
        &self.vault.legacy_applied_batch_ids
    }

    fn anchor_bytes(&self) -> Result<BTreeMap<String, Vec<u8>>> {
        self.anchors
            .iter()
            .map(|anchor| Ok((anchor.anchor_id.clone(), anchor.canonical_toml()?)))
            .collect()
    }

    fn proof_bytes(&self) -> Result<BTreeMap<String, Vec<u8>>> {
        self.proofs
            .iter()
            .map(|(id, proof)| Ok((id.clone(), proof.canonical_toml()?)))
            .collect()
    }
}

pub fn load_and_validate(vault_root: &Path) -> Result<Option<ValidatedTrust>> {
    validate_approval_root_entries(vault_root)?;
    let vault_relative = Path::new(APPROVALS_DIR).join(VAULT_FILE);
    let Some(vault_bytes) = read_vault_relative(vault_root, &vault_relative, MAX_RECORD_BYTES)?
    else {
        let anchors = list_record_files(vault_root, ANCHORS_DIR, "anchor")?;
        let proofs = list_record_files(vault_root, PROOFS_DIR, "approval")?;
        if anchors.is_empty() && proofs.is_empty() {
            return Ok(None);
        }
        return Err(eyre!(
            "approval artifacts exist without immutable approvals/vault.toml"
        ));
    };
    let anchors = load_record_directory(vault_root, ANCHORS_DIR, "anchor")?;
    let proofs = load_record_directory(vault_root, PROOFS_DIR, "approval")?;
    validate_record_set(&vault_bytes, &anchors, &proofs).map(Some)
}

pub fn validate_record_set(
    vault_bytes: &[u8],
    anchor_entries: &BTreeMap<String, Vec<u8>>,
    proof_entries: &BTreeMap<String, Vec<u8>>,
) -> Result<ValidatedTrust> {
    if anchor_entries.is_empty() {
        return Err(eyre!("approval trust contains no anchor records"));
    }
    if anchor_entries.len() > 4096 || proof_entries.len() > 262_144 {
        return Err(eyre!("approval trust record set is oversized"));
    }
    let vault: VaultRecord = parse_canonical_record(vault_bytes, "approval vault")?;
    vault.validate()?;

    let mut proofs = BTreeMap::new();
    let mut nonces = BTreeMap::<String, String>::new();
    for (id, bytes) in proof_entries {
        validate_proof_id(id)?;
        if content_id("approval", bytes) != *id {
            return Err(eyre!(
                "approval proof {id} does not match its content address"
            ));
        }
        let proof: ProofRecord = parse_canonical_record(bytes, "approval proof")?;
        if proof.id()? != *id {
            return Err(eyre!("approval proof {id} has a non-canonical content id"));
        }
        proof
            .validate_self()
            .wrap_err_with(|| format!("invalid approval proof {id}"))?;
        if proof.vault_id != vault.vault_id
            || proof.legacy_applied_batch_ids != vault.legacy_applied_batch_ids
        {
            return Err(eyre!(
                "approval proof {id} belongs to a different vault or genesis allowlist"
            ));
        }
        if let Some(other) = nonces.insert(proof.nonce.clone(), id.clone()) {
            return Err(eyre!(
                "approval proofs {other} and {id} reuse the same nonce"
            ));
        }
        proofs.insert(id.clone(), proof);
    }

    let mut by_epoch = BTreeMap::<u64, AnchorRecord>::new();
    let mut by_id = BTreeMap::<String, AnchorRecord>::new();
    for (id, bytes) in anchor_entries {
        validate_anchor_id(id)?;
        let anchor: AnchorRecord = parse_canonical_record(bytes, "approval anchor")?;
        anchor
            .validate_core_identity()
            .wrap_err_with(|| format!("invalid approval anchor {id}"))?;
        if anchor.anchor_id != *id {
            return Err(eyre!(
                "anchor file {id} does not match its canonical core id"
            ));
        }
        if anchor.core.vault_id != vault.vault_id
            || anchor.core.legacy_applied_batch_ids != vault.legacy_applied_batch_ids
        {
            return Err(eyre!(
                "anchor {id} belongs to a different vault or genesis allowlist"
            ));
        }
        if by_epoch.insert(anchor.core.epoch, anchor.clone()).is_some() {
            return Err(eyre!(
                "approval trust has more than one anchor at epoch {}",
                anchor.core.epoch
            ));
        }
        by_id.insert(id.clone(), anchor);
    }

    let max_epoch = *by_epoch
        .last_key_value()
        .ok_or_else(|| eyre!("approval trust contains no anchor records"))?
        .0;
    let expected_count = max_epoch
        .checked_add(1)
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| eyre!("approval trust epoch is too large"))?;
    if by_epoch.len() != expected_count {
        return Err(eyre!("approval anchor chain has an epoch gap"));
    }
    let mut anchors: Vec<AnchorRecord> = Vec::with_capacity(expected_count);
    for epoch in 0..=max_epoch {
        let anchor = by_epoch
            .get(&epoch)
            .ok_or_else(|| eyre!("approval anchor chain is missing epoch {epoch}"))?;
        if epoch == 0 {
            if anchor.anchor_id != vault.genesis_anchor_id
                || anchor.core.previous_anchor_id.is_some()
            {
                return Err(eyre!(
                    "approval genesis anchor does not match the vault record"
                ));
            }
        } else {
            let previous = anchors
                .last()
                .expect("non-genesis epoch always has predecessor");
            if anchor.core.previous_anchor_id.as_deref() != Some(&previous.anchor_id) {
                return Err(eyre!("approval anchor chain forks at epoch {epoch}"));
            }
        }
        anchors.push(anchor.clone());
    }

    validate_proof_authorities(&vault, &anchors, &by_id, &proofs)?;
    validate_operation_proof_freezes(&anchors, &proofs)?;
    validate_anchor_ceremonies(&anchors, &proofs)?;
    Ok(ValidatedTrust {
        vault,
        anchors,
        proofs,
    })
}

fn validate_operation_proof_freezes(
    anchors: &[AnchorRecord],
    proofs: &BTreeMap<String, ProofRecord>,
) -> Result<()> {
    for pair in anchors.windows(2) {
        let previous = &pair[0];
        let rotation = &pair[1];
        let mut expected = previous
            .core
            .grandfathered_operation_proof_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        expected.extend(
            proofs
                .iter()
                .filter(|(_, proof)| {
                    proof.kind.is_operation() && proof.signer_anchor_id == previous.anchor_id
                })
                .map(|(id, _)| id.clone()),
        );
        let actual = rotation
            .core
            .grandfathered_operation_proof_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        if actual != expected
            || actual.len() != rotation.core.grandfathered_operation_proof_ids.len()
        {
            return Err(eyre!(
                "rotation at epoch {} does not freeze the exact prior operation-proof set",
                rotation.core.epoch
            ));
        }
    }
    Ok(())
}

fn validate_proof_authorities(
    vault: &VaultRecord,
    anchors: &[AnchorRecord],
    by_id: &BTreeMap<String, AnchorRecord>,
    proofs: &BTreeMap<String, ProofRecord>,
) -> Result<()> {
    for (id, proof) in proofs {
        let signer = by_id.get(&proof.signer_anchor_id);
        match proof.kind {
            ProofKind::ConflictReview
            | ProofKind::ConflictApply
            | ProofKind::ConflictAccept
            | ProofKind::ConflictResolve => {
                let signer = signer.ok_or_else(|| {
                    eyre!("operation proof {id} refers to an unknown signer anchor")
                })?;
                require_proof_signer(proof, signer)?;
                if proof.anchor_id != signer.anchor_id || proof.trust_epoch != signer.core.epoch {
                    return Err(eyre!(
                        "operation proof {id} is not bound to its signer trust epoch"
                    ));
                }
            }
            ProofKind::EnrollmentPossession => {
                if proof.trust_epoch != 0
                    || proof.signer_anchor_id != proof.anchor_id
                    || proof.subject_id != proof.anchor_id
                {
                    return Err(eyre!("enrollment proof {id} has inconsistent authority"));
                }
                let anchor = by_id.get(&proof.anchor_id).ok_or_else(|| {
                    eyre!("enrollment proof {id} refers to an unknown target anchor")
                })?;
                require_proof_signer(proof, anchor)?;
            }
            ProofKind::RotationPossession => {
                if proof.trust_epoch == 0
                    || proof.signer_anchor_id != proof.anchor_id
                    || proof.subject_id != proof.anchor_id
                {
                    return Err(eyre!("rotation possession proof {id} is inconsistent"));
                }
                let anchor = by_id.get(&proof.anchor_id).ok_or_else(|| {
                    eyre!("rotation possession proof {id} refers to an unknown target anchor")
                })?;
                require_proof_signer(proof, anchor)?;
            }
            ProofKind::RotationAuthorization => {
                let signer = signer.ok_or_else(|| {
                    eyre!("rotation authorization proof {id} has an unknown old-key signer")
                })?;
                require_proof_signer(proof, signer)?;
                if signer.core.epoch.checked_add(1) != Some(proof.trust_epoch) {
                    return Err(eyre!(
                        "rotation authorization proof {id} is not for the next trust epoch"
                    ));
                }
                let target = by_id.get(&proof.anchor_id).ok_or_else(|| {
                    eyre!("rotation authorization proof {id} refers to an unknown target anchor")
                })?;
                if target.core.previous_anchor_id.as_deref() != Some(&signer.anchor_id) {
                    return Err(eyre!(
                        "rotation authorization proof {id} does not authorize the target predecessor"
                    ));
                }
            }
        }
        if proof.vault_id != vault.vault_id
            || proof.legacy_applied_batch_ids != vault.legacy_applied_batch_ids
        {
            return Err(eyre!("proof {id} changed immutable genesis trust metadata"));
        }
    }
    if anchors.is_empty() {
        return Err(eyre!("approval trust has no active anchors"));
    }
    Ok(())
}

fn require_proof_signer(proof: &ProofRecord, anchor: &AnchorRecord) -> Result<()> {
    if proof.signer_anchor_id != anchor.anchor_id
        || proof.signer_public_key != anchor.core.public_key
    {
        return Err(eyre!(
            "proof signer does not match its immutable anchor key"
        ));
    }
    proof.validate_self().map(|_| ())
}

fn validate_anchor_ceremonies(
    anchors: &[AnchorRecord],
    proofs: &BTreeMap<String, ProofRecord>,
) -> Result<()> {
    let mut linked = BTreeSet::new();
    for (index, anchor) in anchors.iter().enumerate() {
        let possession = proofs.get(&anchor.possession_proof_id).ok_or_else(|| {
            eyre!(
                "anchor {} is missing its possession proof",
                anchor.anchor_id
            )
        })?;
        if !linked.insert(anchor.possession_proof_id.clone()) {
            return Err(eyre!("a ceremony proof is linked by more than one anchor"));
        }
        let expected_kind = if index == 0 {
            ProofKind::EnrollmentPossession
        } else {
            ProofKind::RotationPossession
        };
        validate_ceremony_proof(possession, expected_kind, anchor, anchor)?;

        if index == 0 {
            if anchor.authorization_proof_id.is_some() {
                return Err(eyre!(
                    "genesis anchor unexpectedly has old-key authorization"
                ));
            }
            continue;
        }
        let authorization_id = anchor
            .authorization_proof_id
            .as_ref()
            .ok_or_else(|| eyre!("rotated anchor is missing old-key authorization"))?;
        if !linked.insert(authorization_id.clone()) {
            return Err(eyre!("a ceremony proof is linked by more than one anchor"));
        }
        let authorization = proofs.get(authorization_id).ok_or_else(|| {
            eyre!(
                "anchor {} is missing its authorization proof",
                anchor.anchor_id
            )
        })?;
        validate_ceremony_proof(
            authorization,
            ProofKind::RotationAuthorization,
            anchor,
            &anchors[index - 1],
        )?;
    }
    let ceremony_proof_ids = proofs
        .iter()
        .filter(|(_, proof)| !proof.kind.is_operation())
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>();
    if linked != ceremony_proof_ids {
        return Err(eyre!(
            "approval trust contains an orphan or unlinked ceremony proof"
        ));
    }
    Ok(())
}

fn validate_ceremony_proof(
    proof: &ProofRecord,
    expected_kind: ProofKind,
    target: &AnchorRecord,
    signer: &AnchorRecord,
) -> Result<()> {
    if proof.kind != expected_kind
        || proof.vault_id != target.core.vault_id
        || proof.anchor_id != target.anchor_id
        || proof.trust_epoch != target.core.epoch
        || proof.subject_id != target.anchor_id
        || proof.subject_digest != hex_encode(&target.core.subject_digest()?)
        || proof.legacy_applied_batch_ids != target.core.legacy_applied_batch_ids
    {
        return Err(eyre!(
            "ceremony proof does not bind the exact canonical target anchor core"
        ));
    }
    require_proof_signer(proof, signer)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LedgerProofLink {
    pub proof_id: String,
    pub kind: ProofKind,
    pub subject_id: String,
    pub subject_digest: [u8; 32],
    pub issued_at: i64,
}

pub fn validate_conflict_ledger_links(
    trust: &ValidatedTrust,
    references: &[LedgerProofLink],
    applied_v2_ids: &[String],
) -> Result<()> {
    validate_legacy_batch_ids(applied_v2_ids)?;
    if applied_v2_ids != trust.legacy_applied_batch_ids() {
        return Err(eyre!(
            "current applied-v2 batch set differs from the signed genesis allowlist"
        ));
    }
    let mut linked = BTreeSet::new();
    for reference in references {
        validate_proof_id(&reference.proof_id)?;
        if !reference.kind.is_operation() {
            return Err(eyre!(
                "conflict ledger may reference only operation approvals"
            ));
        }
        if !linked.insert(reference.proof_id.clone()) {
            return Err(eyre!(
                "conflict ledger links the same approval more than once"
            ));
        }
        let proof = trust.proof(&reference.proof_id).ok_or_else(|| {
            eyre!(
                "conflict ledger references missing approval {}",
                reference.proof_id
            )
        })?;
        if proof.kind != reference.kind
            || proof.subject_id != reference.subject_id
            || proof.subject_digest != hex_encode(&reference.subject_digest)
            || proof.issued_at != reference.issued_at
        {
            return Err(eyre!(
                "conflict ledger approval link does not match its signed action/subject"
            ));
        }
    }
    let operation_ids = trust
        .proofs
        .iter()
        .filter(|(_, proof)| proof.kind.is_operation())
        .map(|(id, _)| id)
        .collect::<BTreeSet<_>>();
    let linked_ids = linked.iter().collect::<BTreeSet<_>>();
    if operation_ids != linked_ids {
        return Err(eyre!(
            "approval store contains an orphan or unlinked operation proof"
        ));
    }
    Ok(())
}

pub fn write_enrollment(
    vault_root: &Path,
    vault: &VaultRecord,
    genesis: &AnchorRecord,
    proofs: &[ProofRecord],
) -> Result<ValidatedTrust> {
    vault.validate()?;
    genesis.validate_core_identity()?;
    if genesis.core.epoch != 0
        || genesis.anchor_id != vault.genesis_anchor_id
        || genesis.core.vault_id != vault.vault_id
        || genesis.core.legacy_applied_batch_ids != vault.legacy_applied_batch_ids
    {
        return Err(eyre!(
            "enrollment records do not describe one exact genesis"
        ));
    }
    if let Some(existing) = load_and_validate(vault_root)? {
        if existing.vault == *vault
            && existing.anchors.len() == 1
            && existing.anchors.first() == Some(genesis)
            && proofs
                .iter()
                .all(|proof| proof.id().ok().and_then(|id| existing.proof(&id)).is_some())
        {
            return Ok(existing);
        }
        return Err(eyre!("approval trust is already enrolled"));
    }

    let vault_bytes = vault.canonical_toml()?;
    let anchor_entries = BTreeMap::from([(genesis.anchor_id.clone(), genesis.canonical_toml()?)]);
    let proof_entries = proof_entry_map(proofs)?;
    validate_record_set(&vault_bytes, &anchor_entries, &proof_entries)?;
    ensure_approval_layout(vault_root)?;
    for (id, bytes) in &proof_entries {
        write_immutable_record(vault_root, PROOFS_DIR, id, bytes)?;
    }
    write_immutable_record(
        vault_root,
        ANCHORS_DIR,
        &genesis.anchor_id,
        anchor_entries
            .get(&genesis.anchor_id)
            .expect("genesis was inserted"),
    )?;
    write_immutable_relative(
        vault_root,
        &Path::new(APPROVALS_DIR).join(VAULT_FILE),
        &vault_bytes,
    )?;
    load_and_validate(vault_root)?
        .ok_or_else(|| eyre!("approval enrollment disappeared after publication"))
}

pub fn write_rotation(
    vault_root: &Path,
    anchor: &AnchorRecord,
    proofs: &[ProofRecord],
) -> Result<ValidatedTrust> {
    let current = load_and_validate(vault_root)?
        .ok_or_else(|| eyre!("cannot rotate approval trust before enrollment"))?;
    anchor.validate_core_identity()?;
    let expected_epoch = current
        .tip()
        .core
        .epoch
        .checked_add(1)
        .ok_or_else(|| eyre!("approval trust epoch overflow"))?;
    if anchor.core.previous_anchor_id.as_deref() != Some(&current.tip().anchor_id)
        || anchor.core.epoch != expected_epoch
        || anchor.core.vault_id != current.vault.vault_id
        || anchor.core.legacy_applied_batch_ids != current.vault.legacy_applied_batch_ids
    {
        return Err(eyre!(
            "rotation must extend the unique current tip and preserve genesis metadata"
        ));
    }
    let mut anchor_entries = current.anchor_bytes()?;
    if anchor_entries
        .insert(anchor.anchor_id.clone(), anchor.canonical_toml()?)
        .is_some()
    {
        return Err(eyre!("rotation anchor id already exists"));
    }
    let mut proof_entries = current.proof_bytes()?;
    for (id, bytes) in proof_entry_map(proofs)? {
        if let Some(previous) = proof_entries.insert(id.clone(), bytes.clone())
            && previous != bytes
        {
            return Err(eyre!("proof id {id} collides with different bytes"));
        }
    }
    let vault_bytes = current.vault.canonical_toml()?;
    validate_record_set(&vault_bytes, &anchor_entries, &proof_entries)?;
    ensure_approval_layout(vault_root)?;
    for proof in proofs {
        let id = proof.id()?;
        write_immutable_record(vault_root, PROOFS_DIR, &id, &proof.canonical_toml()?)?;
    }
    write_immutable_record(
        vault_root,
        ANCHORS_DIR,
        &anchor.anchor_id,
        &anchor.canonical_toml()?,
    )?;
    load_and_validate(vault_root)?.ok_or_else(|| eyre!("approval trust disappeared after rotation"))
}

pub fn write_proof(vault_root: &Path, proof: &ProofRecord) -> Result<String> {
    let current = load_and_validate(vault_root)?
        .ok_or_else(|| eyre!("cannot persist an approval before trust enrollment"))?;
    let id = proof.id()?;
    let mut proof_entries = current.proof_bytes()?;
    let bytes = proof.canonical_toml()?;
    if let Some(previous) = proof_entries.insert(id.clone(), bytes.clone())
        && previous != bytes
    {
        return Err(eyre!("proof content address collision"));
    }
    validate_record_set(
        &current.vault.canonical_toml()?,
        &current.anchor_bytes()?,
        &proof_entries,
    )?;
    ensure_approval_layout(vault_root)?;
    write_immutable_record(vault_root, PROOFS_DIR, &id, &bytes)?;
    Ok(id)
}

fn proof_entry_map(proofs: &[ProofRecord]) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut entries = BTreeMap::new();
    for proof in proofs {
        let id = proof.id()?;
        let bytes = proof.canonical_toml()?;
        if entries.insert(id.clone(), bytes).is_some() {
            return Err(eyre!("duplicate proof {id}"));
        }
    }
    Ok(entries)
}

fn validate_approval_root_entries(vault_root: &Path) -> Result<()> {
    let approvals = vault_root.join(APPROVALS_DIR);
    if let Some(paths) = transaction::transaction_paths_under(&approvals, false)? {
        for path in paths {
            if path.file_name().and_then(|name| name.to_str()) != Some(VAULT_FILE) {
                return Err(eyre!(
                    "unsupported file directly below tracked approvals/: {}",
                    path.display()
                ));
            }
        }
        return Ok(());
    }
    let metadata = match fs::symlink_metadata(&approvals) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).wrap_err("failed to inspect approvals directory"),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(eyre!(
            "tracked approvals path must be a non-symlink directory"
        ));
    }
    for entry in fs::read_dir(&approvals).wrap_err("failed to enumerate approvals directory")? {
        let entry = entry.wrap_err("failed to enumerate approvals directory entry")?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| eyre!("approvals directory contains a non-UTF-8 entry"))?;
        let metadata = fs::symlink_metadata(entry.path())
            .wrap_err("failed to inspect approvals directory entry")?;
        match name {
            VAULT_FILE if metadata.is_file() && !metadata.file_type().is_symlink() => {}
            ANCHORS_DIR | PROOFS_DIR if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            }
            _ => return Err(eyre!("unsupported or unsafe approvals entry {name:?}")),
        }
    }
    Ok(())
}

fn load_record_directory(
    vault_root: &Path,
    directory: &str,
    id_prefix: &str,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut records = BTreeMap::new();
    for (id, relative) in list_record_files(vault_root, directory, id_prefix)? {
        let bytes = read_vault_relative(vault_root, &relative, MAX_RECORD_BYTES)?
            .ok_or_else(|| eyre!("approval record disappeared during validation"))?;
        records.insert(id, bytes);
    }
    Ok(records)
}

fn list_record_files(
    vault_root: &Path,
    directory: &str,
    id_prefix: &str,
) -> Result<Vec<(String, PathBuf)>> {
    let relative_dir = Path::new(APPROVALS_DIR).join(directory);
    let absolute_dir = vault_root.join(&relative_dir);
    let paths = if let Some(paths) = transaction::transaction_paths_under(&absolute_dir, false)? {
        paths
    } else {
        let metadata = match fs::symlink_metadata(&absolute_dir) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err)
                    .wrap_err_with(|| format!("failed to inspect {}", absolute_dir.display()));
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(eyre!(
                "approval record directory {} must be a non-symlink directory",
                absolute_dir.display()
            ));
        }
        fs::read_dir(&absolute_dir)
            .wrap_err_with(|| format!("failed to enumerate {}", absolute_dir.display()))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?
    };
    let mut records = Vec::new();
    for absolute in paths {
        let file_name = absolute
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| eyre!("approval record has a non-UTF-8 filename"))?;
        let id = file_name
            .strip_suffix(".toml")
            .ok_or_else(|| eyre!("approval record filename must end in .toml"))?;
        validate_content_id(id, id_prefix)?;
        let relative = relative_dir.join(file_name);
        match transaction::transaction_path_entry(&vault_root.join(&relative))? {
            TransactionPathEntry::Regular { .. } | TransactionPathEntry::Live => {}
            _ => {
                return Err(eyre!(
                    "approval record {} is not a regular file",
                    absolute.display()
                ));
            }
        }
        records.push((id.to_string(), relative));
    }
    records.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(records)
}

fn parse_canonical_record<T>(bytes: &[u8], label: &str) -> Result<T>
where
    T: DeserializeOwned + Serialize,
{
    if bytes.is_empty() || bytes.len() > MAX_RECORD_BYTES {
        return Err(eyre!("{label} is empty or oversized"));
    }
    let text = std::str::from_utf8(bytes).wrap_err_with(|| format!("{label} is not UTF-8"))?;
    let value: T = toml::from_str(text).wrap_err_with(|| format!("malformed {label}"))?;
    if canonical_toml(&value)? != bytes {
        return Err(eyre!("{label} is not in its unique canonical TOML form"));
    }
    Ok(value)
}

fn write_immutable_record(
    vault_root: &Path,
    directory: &str,
    id: &str,
    bytes: &[u8],
) -> Result<()> {
    let prefix = if directory == ANCHORS_DIR {
        "anchor"
    } else {
        "approval"
    };
    validate_content_id(id, prefix)?;
    let relative = Path::new(APPROVALS_DIR)
        .join(directory)
        .join(format!("{id}.toml"));
    write_immutable_relative(vault_root, &relative, bytes)
}

fn write_immutable_relative(vault_root: &Path, relative: &Path, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_RECORD_BYTES {
        return Err(eyre!(
            "refusing to publish an empty or oversized approval record"
        ));
    }
    let path = vault_root.join(relative);
    match transaction::transaction_path_entry(&path)? {
        TransactionPathEntry::Regular {
            bytes: existing, ..
        } if existing == bytes => return Ok(()),
        TransactionPathEntry::Regular { .. } => {
            return Err(eyre!(
                "immutable approval record {} already differs",
                path.display()
            ));
        }
        TransactionPathEntry::Absent => {
            transaction::create_owned_regular(&path, bytes)?;
        }
        TransactionPathEntry::Live => {
            match read_vault_relative(vault_root, relative, MAX_RECORD_BYTES)? {
                Some(existing) if existing == bytes => return Ok(()),
                Some(_) => {
                    return Err(eyre!(
                        "immutable approval record {} already differs",
                        path.display()
                    ));
                }
                None => match transaction::create_owned_regular(&path, bytes) {
                    Ok(()) => {}
                    Err(create_error) => {
                        if read_vault_relative(vault_root, relative, MAX_RECORD_BYTES)?
                            .is_some_and(|existing| existing == bytes)
                        {
                            return Ok(());
                        }
                        return Err(create_error);
                    }
                },
            }
        }
        TransactionPathEntry::Directory | TransactionPathEntry::Symlink { .. } => {
            return Err(eyre!("approval record path {} is unsafe", path.display()));
        }
    }
    sync_directory(path.parent().expect("approval record always has parent"))?;
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReachableTrustState {
    pub source: String,
    pub vault_id: String,
    pub genesis_anchor_id: String,
    pub anchors_by_epoch: BTreeMap<u64, String>,
    pub anchor_record_digests: BTreeMap<String, String>,
    pub proof_ids: BTreeSet<String>,
    pub proof_nonces: BTreeMap<String, String>,
}

impl ReachableTrustState {
    pub fn from_validated(source: impl Into<String>, trust: &ValidatedTrust) -> Self {
        Self {
            source: source.into(),
            vault_id: trust.vault.vault_id.clone(),
            genesis_anchor_id: trust.vault.genesis_anchor_id.clone(),
            anchors_by_epoch: trust
                .anchors
                .iter()
                .map(|anchor| (anchor.core.epoch, anchor.anchor_id.clone()))
                .collect(),
            anchor_record_digests: trust
                .anchors
                .iter()
                .map(|anchor| {
                    (
                        anchor.anchor_id.clone(),
                        hex_encode(&Sha256::digest(
                            anchor
                                .canonical_toml()
                                .expect("validated anchor remains serializable"),
                        )),
                    )
                })
                .collect(),
            proof_ids: trust.proofs.keys().cloned().collect(),
            proof_nonces: trust
                .proofs
                .iter()
                .map(|(id, proof)| (proof.nonce.clone(), id.clone()))
                .collect(),
        }
    }
}

/// Validates append-only stickiness over trust states already extracted from
/// all reachable Git trees.  The Git enumeration layer is intentionally a
/// caller adapter: pass every reachable post-enrollment state here, together
/// with the current validated working-tree state.
pub fn validate_reachable_stickiness(
    current: &ValidatedTrust,
    reachable: &[ReachableTrustState],
) -> Result<()> {
    let mut unique_by_epoch = BTreeMap::<u64, String>::new();
    let mut anchor_record_digests = BTreeMap::<String, String>::new();
    let mut reachable_proof_ids = BTreeSet::<String>::new();
    let mut proof_nonces = BTreeMap::<String, String>::new();
    for state in std::iter::once(ReachableTrustState::from_validated("current", current))
        .chain(reachable.iter().cloned())
    {
        if state.vault_id != current.vault.vault_id
            || state.genesis_anchor_id != current.vault.genesis_anchor_id
        {
            return Err(eyre!(
                "reachable trust state {} has a different vault or genesis",
                state.source
            ));
        }
        for (epoch, anchor_id) in state.anchors_by_epoch {
            validate_anchor_id(&anchor_id)?;
            if let Some(existing) = unique_by_epoch.insert(epoch, anchor_id.clone())
                && existing != anchor_id
            {
                return Err(eyre!(
                    "reachable approval history forks at trust epoch {epoch}"
                ));
            }
        }
        for (anchor_id, digest) in state.anchor_record_digests {
            validate_anchor_id(&anchor_id)?;
            let _ = decode_array_32(&digest, "reachable anchor record digest")?;
            if let Some(existing) = anchor_record_digests.insert(anchor_id.clone(), digest.clone())
                && existing != digest
            {
                return Err(eyre!(
                    "reachable history mutates ceremony proof links for anchor {anchor_id}"
                ));
            }
        }
        for proof_id in state.proof_ids {
            validate_proof_id(&proof_id)?;
            reachable_proof_ids.insert(proof_id);
        }
        for (nonce, proof_id) in state.proof_nonces {
            let _ = decode_array_32(&nonce, "reachable proof nonce")?;
            validate_proof_id(&proof_id)?;
            if let Some(existing) = proof_nonces.insert(nonce, proof_id.clone())
                && existing != proof_id
            {
                return Err(eyre!(
                    "reachable approval proofs reuse one nonce across different records"
                ));
            }
        }
    }
    let (max_epoch, _) = unique_by_epoch
        .last_key_value()
        .ok_or_else(|| eyre!("reachable approval history has no genesis"))?;
    if current.tip().core.epoch != *max_epoch {
        return Err(eyre!(
            "current approval tip is a rollback of reachable trust history"
        ));
    }
    for anchor in current.anchors() {
        if unique_by_epoch.get(&anchor.core.epoch) != Some(&anchor.anchor_id) {
            return Err(eyre!(
                "current approval chain deleted or replaced a reachable anchor"
            ));
        }
    }
    if unique_by_epoch.len() != current.anchors().len() {
        return Err(eyre!(
            "current approval chain does not contain every reachable epoch"
        ));
    }
    let current_state = ReachableTrustState::from_validated("current", current);
    if anchor_record_digests != current_state.anchor_record_digests {
        return Err(eyre!(
            "current approval chain changed or deleted reachable anchor ceremony records"
        ));
    }
    if reachable_proof_ids != current_state.proof_ids {
        return Err(eyre!(
            "current approval store deleted a proof retained by reachable Git history"
        ));
    }
    Ok(())
}

fn ensure_approval_layout(vault_root: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let root = open_directory_absolute(vault_root, "vault root")?;
        let approvals = ensure_child_directory(&root, APPROVALS_DIR)?;
        let _ = ensure_child_directory(&approvals, ANCHORS_DIR)?;
        let _ = ensure_child_directory(&approvals, PROOFS_DIR)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        ensure_directory_portable(&vault_root.join(APPROVALS_DIR))?;
        ensure_directory_portable(&vault_root.join(APPROVALS_DIR).join(ANCHORS_DIR))?;
        ensure_directory_portable(&vault_root.join(APPROVALS_DIR).join(PROOFS_DIR))
    }
}

#[cfg(unix)]
fn open_directory_absolute(path: &Path, label: &str) -> Result<OwnedFd> {
    let encoded = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| eyre!("{label} path contains NUL"))?;
    // SAFETY: encoded is NUL-terminated; O_NOFOLLOW rejects a substituted
    // final directory component and the returned descriptor is newly owned.
    let fd = unsafe {
        libc::open(
            encoded.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error())
            .wrap_err_with(|| format!("failed to open {label} {}", path.display()));
    }
    // SAFETY: fd is a unique successful open result.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn ensure_child_directory(parent: &OwnedFd, name: &str) -> Result<OwnedFd> {
    let encoded = CString::new(name).expect("fixed approval directory has no NUL");
    // SAFETY: parent is live and name is a single fixed component.
    let mut fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            encoded.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 && io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
        // SAFETY: mkdirat is anchored to the already-open parent.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), encoded.as_ptr(), 0o755) } != 0 {
            return Err(io::Error::last_os_error())
                .wrap_err_with(|| format!("failed to create approval directory {name}"));
        }
        // SAFETY: fsync on a live directory descriptor persists its namespace.
        if unsafe { libc::fsync(parent.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error())
                .wrap_err("failed to sync approval directory parent");
        }
        // SAFETY: reopen the created component without following links.
        fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                encoded.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
    }
    if fd < 0 {
        return Err(io::Error::last_os_error())
            .wrap_err_with(|| format!("failed to open approval directory {name}"));
    }
    // SAFETY: fd is a unique successful open result.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(not(unix))]
fn ensure_directory_portable(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(eyre!("approval directory {} is unsafe", path.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(path).wrap_err_with(|| format!("failed to create {}", path.display()))
        }
        Err(err) => Err(err).wrap_err_with(|| format!("failed to inspect {}", path.display())),
    }
}

fn read_vault_relative(vault_root: &Path, relative: &Path, max: usize) -> Result<Option<Vec<u8>>> {
    validate_relative_path(relative)?;
    let absolute = vault_root.join(relative);
    match transaction::transaction_path_entry(&absolute)? {
        TransactionPathEntry::Regular { bytes, .. } => {
            if bytes.len() > max {
                Err(eyre!("approval record {} is oversized", absolute.display()))
            } else {
                Ok(Some(bytes))
            }
        }
        TransactionPathEntry::Absent => Ok(None),
        TransactionPathEntry::Directory | TransactionPathEntry::Symlink { .. } => Err(eyre!(
            "approval record path {} is not a regular file",
            absolute.display()
        )),
        TransactionPathEntry::Live => read_anchored_relative(vault_root, relative, max),
    }
}

fn validate_relative_path(path: &Path) -> Result<()> {
    if path.is_absolute()
        || path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(eyre!(
            "approval path must contain only relative normal components"
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn read_anchored_relative(
    vault_root: &Path,
    relative: &Path,
    max: usize,
) -> Result<Option<Vec<u8>>> {
    let mut directory = open_directory_absolute(vault_root, "vault root")?;
    let components = relative.components().collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            return Err(eyre!("invalid approval relative path"));
        };
        let encoded = CString::new(name.as_bytes())
            .map_err(|_| eyre!("approval path component contains NUL"))?;
        let final_component = index + 1 == components.len();
        let flags = if final_component {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        };
        // SAFETY: directory is live; encoded is one NUL-terminated component.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), encoded.as_ptr(), flags) };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(error).wrap_err_with(|| {
                format!("failed to open approval record {}", relative.display())
            });
        }
        // SAFETY: fd is a unique successful open result.
        let opened = unsafe { OwnedFd::from_raw_fd(fd) };
        if !final_component {
            directory = opened;
            continue;
        }
        let mut file = File::from(opened);
        let metadata = file
            .metadata()
            .wrap_err("failed to inspect opened approval record")?;
        if !metadata.is_file() || metadata.len() > max as u64 {
            return Err(eyre!(
                "approval record is not regular or exceeds its size limit"
            ));
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        Read::by_ref(&mut file)
            .take(max as u64 + 1)
            .read_to_end(&mut bytes)
            .wrap_err("failed to read approval record")?;
        if bytes.len() > max {
            return Err(eyre!("approval record exceeds its size limit"));
        }
        return Ok(Some(bytes));
    }
    Err(eyre!("approval record path has no components"))
}

#[cfg(not(unix))]
fn read_anchored_relative(
    vault_root: &Path,
    relative: &Path,
    max: usize,
) -> Result<Option<Vec<u8>>> {
    let mut current = vault_root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Err(eyre!("invalid approval relative path"));
        };
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(eyre!(
                    "approval path {} contains a symlink",
                    current.display()
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).wrap_err("failed to inspect approval path"),
        }
    }
    read_absolute_regular_bounded(&current, max).map(Some)
}

fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .wrap_err_with(|| format!("failed to sync approval directory {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64ct::{Base64, Encoding};
    use ed25519_dalek::{Signer as _, SigningKey as Ed25519SigningKey};
    use p256::ecdsa::{Signature as P256Signature, SigningKey as P256SigningKey};
    use ssh_key::{LineEnding, Signature, public};

    #[derive(Clone)]
    struct TestEd25519Sk {
        signing: Ed25519SigningKey,
        public_key: String,
    }

    impl TestEd25519Sk {
        fn new(seed: u8) -> Self {
            Self::with_application(seed, SK_APPLICATION)
        }

        fn with_application(seed: u8, application: &str) -> Self {
            let signing = Ed25519SigningKey::from_bytes(&[seed; 32]);
            let raw_public = public::Ed25519PublicKey::from(signing.verifying_key());
            let sk = public::SkEd25519::new(raw_public, application);
            let public_key = PublicKey::new(KeyData::from(sk), "test-comment")
                .to_openssh()
                .unwrap();
            Self {
                signing,
                public_key,
            }
        }

        fn canonical_key(&self) -> String {
            canonical_pinned_key(&self.public_key).unwrap()
        }

        fn sign(&self, challenge: &ApprovalChallenge, flags: u8, counter: u32) -> Vec<u8> {
            self.sign_with(
                challenge,
                flags,
                counter,
                HashAlg::Sha512,
                challenge.namespace(),
            )
        }

        fn sign_with(
            &self,
            challenge: &ApprovalChallenge,
            flags: u8,
            counter: u32,
            hash: HashAlg,
            namespace: &str,
        ) -> Vec<u8> {
            let message = challenge.canonical_bytes().unwrap();
            let sshsig_data = SshSig::signed_data(namespace, hash, &message).unwrap();
            let mut authenticator_data = Vec::new();
            authenticator_data.extend_from_slice(&Sha256::digest(SK_APPLICATION.as_bytes()));
            authenticator_data.push(flags);
            authenticator_data.extend_from_slice(&counter.to_be_bytes());
            authenticator_data.extend_from_slice(&Sha256::digest(&sshsig_data));
            let raw = self.signing.sign(&authenticator_data).to_bytes();
            let mut signature_data = raw.to_vec();
            signature_data.push(flags);
            signature_data.extend_from_slice(&counter.to_be_bytes());
            let signature = Signature::new(Algorithm::SkEd25519, signature_data).unwrap();
            let key = parse_pinned_key(&self.public_key).unwrap();
            SshSig::new(key.key_data().clone(), namespace, hash, signature)
                .unwrap()
                .to_pem(LineEnding::LF)
                .unwrap()
                .into_bytes()
        }
    }

    struct TestP256Sk {
        signing: P256SigningKey,
        public_key: String,
    }

    impl TestP256Sk {
        fn new(seed: u8) -> Self {
            let secret = [seed; 32];
            let signing = P256SigningKey::from_bytes((&secret).into()).unwrap();
            let point = signing.verifying_key().to_encoded_point(false);
            let sk = public::SkEcdsaSha2NistP256::new(point, SK_APPLICATION);
            let public_key = PublicKey::new(KeyData::from(sk), "").to_openssh().unwrap();
            Self {
                signing,
                public_key,
            }
        }

        fn sign(&self, challenge: &ApprovalChallenge, flags: u8, counter: u32) -> Vec<u8> {
            let message = challenge.canonical_bytes().unwrap();
            let sshsig_data =
                SshSig::signed_data(challenge.namespace(), HashAlg::Sha512, &message).unwrap();
            let mut authenticator_data = Vec::new();
            authenticator_data.extend_from_slice(&Sha256::digest(SK_APPLICATION.as_bytes()));
            authenticator_data.push(flags);
            authenticator_data.extend_from_slice(&counter.to_be_bytes());
            authenticator_data.extend_from_slice(&Sha256::digest(&sshsig_data));
            let signature: P256Signature = self.signing.sign(&authenticator_data);
            let mut signature_data = Vec::new();
            put_test_mpint(&mut signature_data, &signature.r().to_bytes());
            put_test_mpint(&mut signature_data, &signature.s().to_bytes());
            signature_data.push(flags);
            signature_data.extend_from_slice(&counter.to_be_bytes());
            let key = parse_pinned_key(&self.public_key).unwrap();
            test_sshsig_pem(
                &key,
                challenge.namespace(),
                HashAlg::Sha512,
                Algorithm::SkEcdsaSha2NistP256,
                &signature_data,
                &[],
            )
        }
    }

    fn put_test_mpint(target: &mut Vec<u8>, bytes: &[u8]) {
        let first = bytes
            .iter()
            .position(|byte| *byte != 0)
            .unwrap_or(bytes.len());
        let bytes = &bytes[first..];
        let leading_zero = bytes.first().is_some_and(|byte| byte & 0x80 != 0);
        let len = bytes.len() + usize::from(leading_zero);
        target.extend_from_slice(&(len as u32).to_be_bytes());
        if leading_zero {
            target.push(0);
        }
        target.extend_from_slice(bytes);
    }

    fn binding() -> TrustBinding {
        TrustBinding::new(
            "vault-sha256-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "anchor-sha256-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            7,
            vec![
                "batch-0000000000000001".to_string(),
                "batch-sha256-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_string(),
            ],
        )
        .unwrap()
    }

    fn fixed_challenge(action: ChallengeAction) -> ApprovalChallenge {
        ApprovalChallenge::with_issued_at_and_nonce(
            ChallengePurpose::ConflictBatch,
            action,
            &binding(),
            "batch-sha256-cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            [0x33; 32],
            1_700_000_000,
            [0x44; 32],
        )
        .unwrap()
    }

    fn proof_for(
        kind: ProofKind,
        challenge: &ApprovalChallenge,
        signer_id: &str,
        key: &TestEd25519Sk,
        counter: u32,
    ) -> ProofRecord {
        ProofRecord::new(
            kind,
            challenge,
            signer_id,
            &key.public_key,
            &key.sign(challenge, REQUIRED_SK_FLAGS, counter),
        )
        .unwrap()
    }

    #[test]
    fn canonical_challenge_is_length_prefixed_and_every_binding_perturbation_fails() {
        let key = TestEd25519Sk::new(1);
        let challenge = fixed_challenge(ChallengeAction::Apply);
        let encoded = challenge.canonical_bytes().unwrap();
        assert_eq!(
            u32::from_be_bytes(encoded[..4].try_into().unwrap()) as usize,
            CHALLENGE_DOMAIN.len()
        );
        let signature = key.sign(&challenge, REQUIRED_SK_FLAGS, 91);
        assert_eq!(
            verify_sshsig(&key.public_key, &challenge, &signature).unwrap(),
            VerifiedSshSig {
                flags: REQUIRED_SK_FLAGS,
                counter: 91
            }
        );

        let mut perturbations = Vec::new();
        let mut changed = challenge.clone();
        changed.action = ChallengeAction::Review;
        perturbations.push(changed);
        let mut changed = challenge.clone();
        changed.purpose = ChallengePurpose::TrustRotation;
        changed.action = ChallengeAction::RotateAuthorize;
        perturbations.push(changed);
        let mut changed = challenge.clone();
        changed.vault_id.push('x');
        perturbations.push(changed);
        let mut changed = challenge.clone();
        changed.anchor_id.replace_range(14..15, "c");
        perturbations.push(changed);
        let mut changed = challenge.clone();
        changed.subject_id.push('x');
        perturbations.push(changed);
        let mut changed = challenge.clone();
        changed.subject_digest[0] ^= 1;
        perturbations.push(changed);
        let mut changed = challenge.clone();
        changed.nonce[0] ^= 1;
        perturbations.push(changed);
        let mut changed = challenge.clone();
        changed.trust_epoch += 1;
        perturbations.push(changed);
        let mut changed = challenge.clone();
        changed.issued_at += 1;
        perturbations.push(changed);
        let mut changed = challenge.clone();
        changed.legacy_applied_batch_ids.pop();
        perturbations.push(changed);
        for changed in perturbations {
            assert!(verify_sshsig(&key.public_key, &changed, &signature).is_err());
        }
        let wrong_key = TestEd25519Sk::new(2);
        assert!(verify_sshsig(&wrong_key.public_key, &challenge, &signature).is_err());
    }

    #[test]
    fn verifier_requires_sk_policy_namespace_hash_reserved_up_and_uv() {
        let key = TestEd25519Sk::new(3);
        let challenge = fixed_challenge(ChallengeAction::Resolve);
        for flags in [0, 0x01, 0x04] {
            let signature = key.sign(&challenge, flags, 1);
            assert!(verify_sshsig(&key.public_key, &challenge, &signature).is_err());
        }
        let wrong_hash = key.sign_with(
            &challenge,
            REQUIRED_SK_FLAGS,
            1,
            HashAlg::Sha256,
            challenge.namespace(),
        );
        assert!(verify_sshsig(&key.public_key, &challenge, &wrong_hash).is_err());
        let wrong_namespace = key.sign_with(
            &challenge,
            REQUIRED_SK_FLAGS,
            1,
            HashAlg::Sha512,
            "rem-conflict-apply-v1",
        );
        assert!(verify_sshsig(&key.public_key, &challenge, &wrong_namespace).is_err());

        let valid = key.sign(&challenge, REQUIRED_SK_FLAGS, 2);
        let parsed = SshSig::from_pem(&valid).unwrap();
        let reserved = sshsig_with_reserved(&parsed, b"not-empty");
        assert!(verify_sshsig(&key.public_key, &challenge, &reserved).is_err());
        assert!(verify_sshsig(&key.public_key, &challenge, b"not an sshsig").is_err());
        assert!(
            verify_sshsig(
                &key.public_key,
                &challenge,
                &vec![b'A'; MAX_SIGNATURE_BYTES + 1]
            )
            .is_err()
        );

        let wrong_app = TestEd25519Sk::with_application(3, "ssh:");
        assert!(canonical_pinned_key(&wrong_app.public_key).is_err());
    }

    #[test]
    fn verifier_accepts_p256_security_key_and_exposes_counter() {
        let key = TestP256Sk::new(9);
        let challenge = fixed_challenge(ChallengeAction::Accept);
        let signature = key.sign(&challenge, REQUIRED_SK_FLAGS, 0x0102_0304);
        let verified = verify_sshsig(&key.public_key, &challenge, &signature).unwrap();
        assert_eq!(verified.counter, 0x0102_0304);
        assert_eq!(verified.flags, REQUIRED_SK_FLAGS);
        let proof = ProofRecord::new(
            ProofKind::ConflictAccept,
            &challenge,
            binding().anchor_id,
            &key.public_key,
            &signature,
        )
        .unwrap();
        proof.validate_self().unwrap();
        let reparsed: ProofRecord =
            parse_canonical_record(&proof.canonical_toml().unwrap(), "p256 proof").unwrap();
        assert_eq!(reparsed.id().unwrap(), proof.id().unwrap());
    }

    #[test]
    fn proof_records_are_strict_canonical_and_content_addressed() {
        let key = TestEd25519Sk::new(4);
        let challenge = fixed_challenge(ChallengeAction::Review);
        let proof = proof_for(
            ProofKind::ConflictReview,
            &challenge,
            &binding().anchor_id,
            &key,
            3,
        );
        let id = proof.id().unwrap();
        assert!(id.starts_with("approval-sha256-"));
        let bytes = proof.canonical_toml().unwrap();
        let parsed: ProofRecord = parse_canonical_record(&bytes, "proof").unwrap();
        assert_eq!(parsed, proof);
        let mut unknown = bytes.clone();
        unknown.extend_from_slice(b"unknown_field = 1\n");
        assert!(parse_canonical_record::<ProofRecord>(&unknown, "proof").is_err());
        let mut changed = proof.clone();
        changed.counter += 1;
        assert!(changed.validate_self().is_err());
    }

    #[test]
    fn enrollment_rotation_and_current_tree_chain_validate_offline() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let old_key = TestEd25519Sk::new(5);
        let allowlist = vec!["batch-0000000000000001".to_string()];
        let genesis_core = AnchorCore::genesis(
            generate_vault_id().unwrap(),
            &old_key.public_key,
            allowlist.clone(),
        )
        .unwrap();
        let enrollment = ApprovalChallenge::enrollment(&genesis_core).unwrap();
        let genesis_id = genesis_core.anchor_id().unwrap();
        let enrollment_proof = proof_for(
            ProofKind::EnrollmentPossession,
            &enrollment,
            &genesis_id,
            &old_key,
            10,
        );
        let genesis =
            AnchorRecord::enrollment(genesis_core.clone(), enrollment_proof.id().unwrap()).unwrap();
        let vault = VaultRecord::new(&genesis_core).unwrap();
        let enrolled = write_enrollment(
            root,
            &vault,
            &genesis,
            std::slice::from_ref(&enrollment_proof),
        )
        .unwrap();
        assert_eq!(enrolled.tip().core.epoch, 0);

        let pre_rotation_challenge = ApprovalChallenge::apply(
            &enrolled.binding().unwrap(),
            "batch-sha256-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            [0x61; 32],
        )
        .unwrap();
        let pre_rotation_proof = proof_for(
            ProofKind::ConflictApply,
            &pre_rotation_challenge,
            &genesis.anchor_id,
            &old_key,
            10,
        );
        let pre_rotation_proof_id = write_proof(root, &pre_rotation_proof).unwrap();
        let before_rotation = load_and_validate(root).unwrap().unwrap();

        let new_key = TestEd25519Sk::new(6);
        let rotation_core = AnchorCore::rotation(&before_rotation, &new_key.public_key).unwrap();
        assert_eq!(rotation_core.legacy_applied_batch_ids, allowlist);
        assert_eq!(
            rotation_core.grandfathered_operation_proof_ids,
            vec![pre_rotation_proof_id.clone()]
        );
        let authorization = ApprovalChallenge::rotation_authorization(&rotation_core).unwrap();
        let possession = ApprovalChallenge::rotation_possession(&rotation_core).unwrap();
        let authorization_proof = proof_for(
            ProofKind::RotationAuthorization,
            &authorization,
            &genesis.anchor_id,
            &old_key,
            11,
        );
        let rotation_id = rotation_core.anchor_id().unwrap();
        let possession_proof = proof_for(
            ProofKind::RotationPossession,
            &possession,
            &rotation_id,
            &new_key,
            12,
        );
        let rotation = AnchorRecord::rotation(
            rotation_core,
            authorization_proof.id().unwrap(),
            possession_proof.id().unwrap(),
        )
        .unwrap();

        // write_rotation validates the complete prospective record set before
        // publishing anything.  Even a correctly dual-signed rotation cannot
        // omit an operation proof that existed under the old tip.
        let mut incomplete_freeze_core = rotation.core.clone();
        incomplete_freeze_core
            .grandfathered_operation_proof_ids
            .clear();
        let incomplete_authorization =
            ApprovalChallenge::rotation_authorization(&incomplete_freeze_core).unwrap();
        let incomplete_possession =
            ApprovalChallenge::rotation_possession(&incomplete_freeze_core).unwrap();
        let incomplete_authorization_proof = proof_for(
            ProofKind::RotationAuthorization,
            &incomplete_authorization,
            &genesis.anchor_id,
            &old_key,
            13,
        );
        let incomplete_rotation_id = incomplete_freeze_core.anchor_id().unwrap();
        let incomplete_possession_proof = proof_for(
            ProofKind::RotationPossession,
            &incomplete_possession,
            &incomplete_rotation_id,
            &new_key,
            14,
        );
        let incomplete_rotation = AnchorRecord::rotation(
            incomplete_freeze_core,
            incomplete_authorization_proof.id().unwrap(),
            incomplete_possession_proof.id().unwrap(),
        )
        .unwrap();
        assert!(
            write_rotation(
                root,
                &incomplete_rotation,
                &[incomplete_authorization_proof, incomplete_possession_proof,],
            )
            .is_err()
        );
        let after_rejected_rotation = load_and_validate(root).unwrap().unwrap();
        assert_eq!(after_rejected_rotation.tip().core.epoch, 0);
        assert_eq!(
            after_rejected_rotation.proofs().len(),
            before_rotation.proofs().len()
        );

        let rotated = write_rotation(
            root,
            &rotation,
            &[authorization_proof.clone(), possession_proof.clone()],
        )
        .unwrap();
        assert_eq!(rotated.tip().anchor_id, rotation.anchor_id);
        assert_eq!(rotated.tip().core.epoch, 1);
        assert_eq!(load_and_validate(root).unwrap().unwrap().anchors().len(), 2);
        let pre_rotation_history =
            ReachableTrustState::from_validated("pre-rotation-ref", &before_rotation);
        validate_reachable_stickiness(&rotated, &[pre_rotation_history]).unwrap();

        // The current tip remains live.  Its operation proofs are accepted now
        // and become part of the cumulative freeze in the next rotation.
        let current_tip_challenge = ApprovalChallenge::review(
            &rotated.binding().unwrap(),
            "batch-sha256-cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            [0x63; 32],
        )
        .unwrap();
        let current_tip_proof = proof_for(
            ProofKind::ConflictReview,
            &current_tip_challenge,
            &rotation.anchor_id,
            &new_key,
            15,
        );
        let current_tip_proof_id = write_proof(root, &current_tip_proof).unwrap();
        let current_with_tip_proof = load_and_validate(root).unwrap().unwrap();
        let next_key = TestEd25519Sk::new(7);
        let next_rotation_core =
            AnchorCore::rotation(&current_with_tip_proof, &next_key.public_key).unwrap();
        let mut expected_cumulative_freeze = vec![pre_rotation_proof_id, current_tip_proof_id];
        expected_cumulative_freeze.sort();
        assert_eq!(
            next_rotation_core.grandfathered_operation_proof_ids,
            expected_cumulative_freeze
        );
        let next_authorization =
            ApprovalChallenge::rotation_authorization(&next_rotation_core).unwrap();
        let next_possession = ApprovalChallenge::rotation_possession(&next_rotation_core).unwrap();
        let next_authorization_proof = proof_for(
            ProofKind::RotationAuthorization,
            &next_authorization,
            &rotation.anchor_id,
            &new_key,
            16,
        );
        let next_rotation_id = next_rotation_core.anchor_id().unwrap();
        let next_possession_proof = proof_for(
            ProofKind::RotationPossession,
            &next_possession,
            &next_rotation_id,
            &next_key,
            17,
        );
        let next_rotation = AnchorRecord::rotation(
            next_rotation_core,
            next_authorization_proof.id().unwrap(),
            next_possession_proof.id().unwrap(),
        )
        .unwrap();
        let twice_rotated = write_rotation(
            root,
            &next_rotation,
            &[next_authorization_proof, next_possession_proof],
        )
        .unwrap();
        assert_eq!(twice_rotated.tip().core.epoch, 2);
        validate_reachable_stickiness(
            &twice_rotated,
            &[
                ReachableTrustState::from_validated("pre-rotation-ref", &before_rotation),
                ReachableTrustState::from_validated("first-rotation-ref", &current_with_tip_proof),
            ],
        )
        .unwrap();

        // A compromised old key cannot append a post-rotation proof: the
        // immutable, jointly signed rotation core froze the exact old-key set.
        let late_old_challenge = ApprovalChallenge::resolve(
            &genesis.core.binding().unwrap(),
            "conflict-sha256-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            [0x62; 32],
        )
        .unwrap();
        let late_old_proof = proof_for(
            ProofKind::ConflictResolve,
            &late_old_challenge,
            &genesis.anchor_id,
            &old_key,
            99,
        );
        assert!(write_proof(root, &late_old_proof).is_err());
        let mut late_records = twice_rotated.proof_bytes().unwrap();
        late_records.insert(
            late_old_proof.id().unwrap(),
            late_old_proof.canonical_toml().unwrap(),
        );
        assert!(
            validate_record_set(
                &twice_rotated.vault.canonical_toml().unwrap(),
                &twice_rotated.anchor_bytes().unwrap(),
                &late_records,
            )
            .is_err()
        );
        // The same late proof is locally valid on an unrotated side branch,
        // but reachable-history stickiness rejects it against the frozen
        // current chain unless it was present at the rotation ceremony.
        let mut late_branch_records = before_rotation.proof_bytes().unwrap();
        late_branch_records.insert(
            late_old_proof.id().unwrap(),
            late_old_proof.canonical_toml().unwrap(),
        );
        let late_branch = validate_record_set(
            &before_rotation.vault.canonical_toml().unwrap(),
            &before_rotation.anchor_bytes().unwrap(),
            &late_branch_records,
        )
        .unwrap();
        assert!(
            validate_reachable_stickiness(
                &twice_rotated,
                &[ReachableTrustState::from_validated(
                    "late-old-key-branch",
                    &late_branch,
                )],
            )
            .is_err()
        );

        // The same invariant applies to every historical epoch, not just the
        // genesis key.  An epoch-1 proof created after epoch 2 exists is valid
        // only on the old branch and cannot re-enter current/reachable state.
        let late_intermediate_challenge = ApprovalChallenge::accept(
            &rotation.core.binding().unwrap(),
            "conflict-sha256-dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            [0x64; 32],
        )
        .unwrap();
        let late_intermediate_proof = proof_for(
            ProofKind::ConflictAccept,
            &late_intermediate_challenge,
            &rotation.anchor_id,
            &new_key,
            100,
        );
        assert!(write_proof(root, &late_intermediate_proof).is_err());
        let mut late_intermediate_records = current_with_tip_proof.proof_bytes().unwrap();
        late_intermediate_records.insert(
            late_intermediate_proof.id().unwrap(),
            late_intermediate_proof.canonical_toml().unwrap(),
        );
        let late_intermediate_branch = validate_record_set(
            &current_with_tip_proof.vault.canonical_toml().unwrap(),
            &current_with_tip_proof.anchor_bytes().unwrap(),
            &late_intermediate_records,
        )
        .unwrap();
        assert!(
            validate_reachable_stickiness(
                &twice_rotated,
                &[ReachableTrustState::from_validated(
                    "late-intermediate-key-branch",
                    &late_intermediate_branch,
                )],
            )
            .is_err()
        );

        let anchor_path = root
            .join(APPROVALS_DIR)
            .join(ANCHORS_DIR)
            .join(format!("{}.toml", rotation.anchor_id));
        let mut tampered = fs::read(&anchor_path).unwrap();
        tampered.extend_from_slice(b"unknown = true\n");
        fs::write(&anchor_path, tampered).unwrap();
        assert!(load_and_validate(root).is_err());
    }

    #[test]
    fn chain_rejects_allowlist_change_fork_rollback_and_orphan_operation_proof() {
        let key = TestEd25519Sk::new(7);
        let core = AnchorCore::genesis(
            "vault-sha256-dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            &key.public_key,
            vec!["batch-0000000000000001".to_string()],
        )
        .unwrap();
        let challenge = ApprovalChallenge::enrollment(&core).unwrap();
        let proof = proof_for(
            ProofKind::EnrollmentPossession,
            &challenge,
            &core.anchor_id().unwrap(),
            &key,
            1,
        );
        let anchor = AnchorRecord::enrollment(core.clone(), proof.id().unwrap()).unwrap();
        let vault = VaultRecord::new(&core).unwrap();
        let trust = validate_record_set(
            &vault.canonical_toml().unwrap(),
            &BTreeMap::from([(anchor.anchor_id.clone(), anchor.canonical_toml().unwrap())]),
            &BTreeMap::from([(proof.id().unwrap(), proof.canonical_toml().unwrap())]),
        )
        .unwrap();

        let rogue_key = TestEd25519Sk::new(8);
        let rogue_core = AnchorCore::genesis(
            core.vault_id.clone(),
            &rogue_key.public_key,
            core.legacy_applied_batch_ids.clone(),
        )
        .unwrap();
        let rogue_challenge = ApprovalChallenge::enrollment(&rogue_core).unwrap();
        let rogue_proof = proof_for(
            ProofKind::EnrollmentPossession,
            &rogue_challenge,
            &rogue_core.anchor_id().unwrap(),
            &rogue_key,
            2,
        );
        let mut proof_records = trust.proof_bytes().unwrap();
        proof_records.insert(
            rogue_proof.id().unwrap(),
            rogue_proof.canonical_toml().unwrap(),
        );
        let orphan_error = validate_record_set(
            &trust.vault.canonical_toml().unwrap(),
            &trust.anchor_bytes().unwrap(),
            &proof_records,
        )
        .unwrap_err();
        assert!(
            orphan_error.to_string().contains("unknown target anchor"),
            "{orphan_error:?}"
        );

        let state = ReachableTrustState::from_validated("main", &trust);
        validate_reachable_stickiness(&trust, std::slice::from_ref(&state)).unwrap();
        let mut fork = state.clone();
        fork.anchors_by_epoch.insert(
            0,
            "anchor-sha256-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
                .to_string(),
        );
        assert!(validate_reachable_stickiness(&trust, &[fork]).is_err());
        let mut rollback = state;
        rollback.anchors_by_epoch.insert(
            1,
            "anchor-sha256-ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
                .to_string(),
        );
        assert!(validate_reachable_stickiness(&trust, &[rollback]).is_err());

        let operation_challenge = ApprovalChallenge::apply(
            &trust.binding().unwrap(),
            "batch-sha256-cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            [0x55; 32],
        )
        .unwrap();
        let operation = proof_for(
            ProofKind::ConflictApply,
            &operation_challenge,
            &anchor.anchor_id,
            &key,
            2,
        );
        let mut operation_proofs = trust.proof_bytes().unwrap();
        operation_proofs.insert(operation.id().unwrap(), operation.canonical_toml().unwrap());
        let trust_with_operation = validate_record_set(
            &trust.vault.canonical_toml().unwrap(),
            &trust.anchor_bytes().unwrap(),
            &operation_proofs,
        );
        let trust_with_operation = trust_with_operation.unwrap();
        let mut duplicate_nonce_challenge = operation_challenge.clone();
        duplicate_nonce_challenge.action = ChallengeAction::Review;
        let duplicate_nonce_proof = proof_for(
            ProofKind::ConflictReview,
            &duplicate_nonce_challenge,
            &anchor.anchor_id,
            &key,
            3,
        );
        let mut duplicate_nonce_records = operation_proofs.clone();
        duplicate_nonce_records.insert(
            duplicate_nonce_proof.id().unwrap(),
            duplicate_nonce_proof.canonical_toml().unwrap(),
        );
        assert!(
            validate_record_set(
                &trust.vault.canonical_toml().unwrap(),
                &trust.anchor_bytes().unwrap(),
                &duplicate_nonce_records,
            )
            .is_err()
        );
        let link = LedgerProofLink {
            proof_id: operation.id().unwrap(),
            kind: ProofKind::ConflictApply,
            subject_id: operation_challenge.subject_id.clone(),
            subject_digest: operation_challenge.subject_digest,
            issued_at: operation_challenge.issued_at,
        };
        assert!(
            validate_conflict_ledger_links(
                &trust_with_operation,
                std::slice::from_ref(&link),
                &trust.vault.legacy_applied_batch_ids,
            )
            .is_ok()
        );
        assert!(
            validate_conflict_ledger_links(
                &trust_with_operation,
                &[],
                &trust.vault.legacy_applied_batch_ids,
            )
            .is_err()
        );
        let mut wrong_link = link;
        wrong_link.subject_digest[0] ^= 1;
        assert!(
            validate_conflict_ledger_links(
                &trust_with_operation,
                &[wrong_link],
                &trust.vault.legacy_applied_batch_ids,
            )
            .is_err()
        );

        let mut changed = core;
        changed.legacy_applied_batch_ids = vec!["batch-0000000000000002".to_string()];
        assert_ne!(changed.anchor_id().unwrap(), anchor.anchor_id);
    }

    #[test]
    fn signer_configuration_and_vault_ids_fail_closed() {
        let first = generate_vault_id().unwrap();
        let second = generate_vault_id().unwrap();
        assert_ne!(first, second);
        assert!(first.starts_with("vault-sha256-"));
        assert!(ExternalSigner::new("ssh-keygen", "/tmp/key", Duration::from_secs(1)).is_err());
        assert!(
            ExternalSigner::new(
                "/definitely/missing/ssh-keygen",
                "/definitely/missing/key",
                Duration::from_secs(1)
            )
            .is_err()
        );
        let key = TestEd25519Sk::new(8);
        assert!(
            public_key_fingerprint(&key.canonical_key())
                .unwrap()
                .starts_with("SHA256:")
        );
    }

    fn sshsig_with_reserved(signature: &SshSig, reserved: &[u8]) -> Vec<u8> {
        assert_eq!(signature.algorithm(), Algorithm::SkEd25519);
        let key = PublicKey::new(signature.public_key().clone(), "");
        test_sshsig_pem(
            &key,
            signature.namespace(),
            signature.hash_alg(),
            signature.algorithm(),
            signature.signature_bytes(),
            reserved,
        )
    }

    fn test_sshsig_pem(
        key: &PublicKey,
        namespace: &str,
        hash: HashAlg,
        algorithm: Algorithm,
        raw_signature: &[u8],
        reserved: &[u8],
    ) -> Vec<u8> {
        let public_key = key.to_bytes().unwrap();
        let split = raw_signature.len() - 5;
        let mut inner = Vec::new();
        put_ssh_string(&mut inner, algorithm.as_str().as_bytes());
        put_ssh_string(&mut inner, &raw_signature[..split]);
        inner.extend_from_slice(&raw_signature[split..]);

        let mut binary = b"SSHSIG".to_vec();
        binary.extend_from_slice(&SshSig::VERSION.to_be_bytes());
        put_ssh_string(&mut binary, &public_key);
        put_ssh_string(&mut binary, namespace.as_bytes());
        put_ssh_string(&mut binary, reserved);
        put_ssh_string(&mut binary, hash.as_str().as_bytes());
        put_ssh_string(&mut binary, &inner);
        let base64 = Base64::encode_string(&binary);
        let mut pem = String::from("-----BEGIN SSH SIGNATURE-----\n");
        for line in base64.as_bytes().chunks(70) {
            pem.push_str(std::str::from_utf8(line).unwrap());
            pem.push('\n');
        }
        pem.push_str("-----END SSH SIGNATURE-----\n");
        pem.into_bytes()
    }

    fn put_ssh_string(target: &mut Vec<u8>, value: &[u8]) {
        target.extend_from_slice(&(value.len() as u32).to_be_bytes());
        target.extend_from_slice(value);
    }
}
