//! Unsigned v1 evidence-provenance projection.

use crate::evaluation::local_acquisition_profiles;
use crate::source::{repository_identity, source_commit};
use crate::{PreparedObligations, PreparedSession};
use eqm_domain::{RepositoryIdentity, Sha256Digest, ToolVersion, UtcInstant};
use eqm_manifest::confined::{ConfinedFile, ConfinedReadError, MAX_INGRESS_BATCH_BYTES};
use eqm_protocol::{
    AttestationPredicateDto, AttestationSubjectDto, EvidenceResultDto, InTotoStatementDto,
    SubjectDigestDto,
};
use std::collections::BTreeSet;
use std::error::Error;
use std::path::{Path, PathBuf};

/// Confines a v1 original to its repository, consumes the shared read budget,
/// and checks the exact evidence digest before returning the decoded result.
pub fn read_evidence_result(
    root: &Path,
    path: &Path,
    remaining: &mut usize,
) -> Result<EvidenceResultDto, Box<dyn Error>> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "evidence escaped repository confinement")?;
    let bounded_error = |error| -> Box<dyn Error> {
        match error {
            ConfinedReadError::Symlink
            | ConfinedReadError::WrongType
            | ConfinedReadError::TooLarge => "evidence must be a bounded regular file".into(),
            _ => error.into(),
        }
    };
    let file = ConfinedFile::open(root, relative).map_err(bounded_error)?;
    if file.byte_len() > *remaining as u64 {
        return Err("evidence batch exceeds the aggregate byte limit".into());
    }
    let bytes = file
        .read(eqm_domain::MAX_RAW_EVIDENCE_BYTES, remaining)
        .map_err(bounded_error)?;
    EvidenceResultDto::decode(&bytes)
}

/// Projects the existing unsigned v1 statement for an exact set of evidence originals.
/// Evaluated conclusions and signing require the canonical decision projection.
pub fn attest_evidence(
    session: &PreparedSession,
    paths: &[PathBuf],
    scope: &PreparedObligations<'_>,
    observed_at: UtcInstant,
) -> Result<InTotoStatementDto, Box<dyn Error>> {
    if !scope.universe().matches_graph(session.finalized())
        || scope.universe().mode() != eqm_engine::EvaluationMode::Development
    {
        return Err("evidence statement scope does not bind the prepared workspace".into());
    }
    if paths.len() > eqm_manifest::confined::MAX_INGRESS_ENTRIES {
        return Err("evidence selection exceeds the entry limit".into());
    }
    let root = session.repository_root();
    let mut remaining = MAX_INGRESS_BATCH_BYTES;
    let evidence = paths
        .iter()
        .map(|path| read_evidence_result(root, path, &mut remaining))
        .collect::<Result<Vec<_>, _>>()?;
    let first = evidence
        .first()
        .ok_or("attestation requires at least one validated evidence result")?;
    let subject = &first.subject;
    if evidence.iter().any(|value| &value.subject != subject) {
        return Err("evidence subjects do not match exactly".into());
    }
    let workspace_digest = session.workspace_digest().to_string();
    let repository: RepositoryIdentity = subject.repository.parse()?;
    let actual_repository = repository_identity(root)?;
    let actual_commit = source_commit(root)?;
    if Sha256Digest::hash_content(repository.as_str().as_bytes()).to_string()
        != subject.repository_id_digest
        || subject.target_configuration_digest != workspace_digest
        || repository != actual_repository
        || subject.source_commit != actual_commit.as_str()
    {
        return Err("evidence subject does not bind the prepared workspace".into());
    }
    if evidence
        .iter()
        .any(|value| value.policy_digest != first.policy_digest)
    {
        return Err("evidence policy digest values differ".into());
    }
    if first.policy_digest != workspace_digest {
        return Err("evidence policy digest does not bind the prepared workspace".into());
    }
    if evidence
        .iter()
        .any(|value| value.runtime_facts_digest != first.runtime_facts_digest)
    {
        return Err("evidence runtime facts digest values differ".into());
    }
    if evidence
        .iter()
        .any(|value| value.release_record_digest != first.release_record_digest)
    {
        return Err("evidence release record digest values differ".into());
    }
    let profile_values = local_acquisition_profiles(scope.selection())?;
    if evidence
        .iter()
        .any(|value| value.profile_values != profile_values)
    {
        return Err("evidence profile values do not bind the prepared selection".into());
    }
    let subject_coordinates = evidence
        .iter()
        .map(|value| {
            let digest = value
                .subject
                .target_configuration_digest
                .strip_prefix("sha256:")
                .ok_or("target configuration digest")?;
            Ok((format!("target:{}", value.target), digest.to_owned()))
        })
        .collect::<Result<BTreeSet<_>, Box<dyn Error>>>()?;
    let subjects = subject_coordinates
        .into_iter()
        .map(|(name, sha256)| AttestationSubjectDto {
            name,
            digest: SubjectDigestDto { sha256 },
        })
        .collect();
    let legacy_trust_projection =
        Sha256Digest::hash_content(format!("eqm:v1:trust-config\0{workspace_digest}").as_bytes());
    let release_status = if first.release_record_digest.is_some() {
        "unknown"
    } else {
        "not_applicable"
    };
    Ok(InTotoStatementDto::new(
        subjects,
        AttestationPredicateDto {
            tool_version: ToolVersion::CURRENT.as_str().to_owned(),
            command: "attest".to_owned(),
            workspace_digest,
            policy_digest: first.policy_digest.clone(),
            profile_values,
            evaluation_subject: subject.clone(),
            evidence_digests: evidence
                .iter()
                .map(|value| value.result_digest.clone())
                .collect(),
            runtime_facts_digest: first.runtime_facts_digest.clone(),
            release_record_digest: first.release_record_digest.clone(),
            trust_config_digest: legacy_trust_projection.to_string(),
            evaluated_at: observed_at.to_string(),
            conformance: "unknown".to_owned(),
            equivalence: "unknown".to_owned(),
            release_status: release_status.to_owned(),
            waivers: BTreeSet::new(),
        },
    )?)
}
