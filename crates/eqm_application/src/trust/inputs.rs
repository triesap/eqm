//! Exact signed originals for every supporting verification object.

use super::{
    VerificationCoordinates, VerificationError, VerificationOriginals, VerificationPolicy,
    VerificationRequest,
};
use eqm_domain::{DurationMillis, EvidenceSubject, Sha256Digest, UtcInstant};
use eqm_engine::{
    FreshnessLimits, ObservationAge, ReleaseSubject, VerificationObject, classify_observation_age,
};
use eqm_protocol::{
    CheckedSubjectManifestV2, EvidenceResultDto, EvidenceSubjectDto, EvidenceSubjectV2Dto,
    ExpectedSubjectAxis, ExpectedSubjectConfiguration, ExpectedSubjectContext, FactValueDto,
    FactValueV2Dto, InventoryDto, ProfileValueDto, ReleaseRecordDto, RuntimeFactDto,
    RuntimeFactsDto, RuntimeFactsV2Dto, SubjectMatchMode, match_subjects,
};
use eqm_runner::InventoryObservation;

pub(crate) fn checked_runtime_v1(
    bytes: &[u8],
    subject: &EvidenceSubject,
    digest: Sha256Digest,
) -> Result<RuntimeFactsDto, VerificationError> {
    let record =
        RuntimeFactsDto::from_exact_json(bytes).map_err(|_| VerificationError::InvalidRequest)?;
    if record.facts_digest != digest.to_string()
        || record.subject != EvidenceSubjectDto::from(subject)
    {
        return Err(VerificationError::InvalidRequest);
    }
    Ok(record)
}

pub(crate) fn checked_runtime_v2(
    record: RuntimeFactsV2Dto,
    subject: &EvidenceSubject,
    digest: Sha256Digest,
) -> Result<RuntimeFactsDto, VerificationError> {
    if record.facts_digest != digest.to_string()
        || !EvidenceSubjectV2Dto::try_from(subject).is_ok_and(|expected| record.subject == expected)
    {
        return Err(VerificationError::InvalidRequest);
    }
    runtime_projection(record, subject)
}

fn runtime_projection(
    record: RuntimeFactsV2Dto,
    subject: &EvidenceSubject,
) -> Result<RuntimeFactsDto, VerificationError> {
    let mut profile_values = record
        .profile_values
        .into_iter()
        .map(|value| {
            let invalid = |_| VerificationError::InvalidRequest;
            Ok(ProfileValueDto::from_parts(
                &eqm_domain::ProfileId::new(value.profile)
                    .map_err(|_| VerificationError::InvalidRequest)?,
                eqm_domain::Revision::new(value.revision.get()).map_err(invalid)?,
                &eqm_domain::DimensionId::new(value.dimension)
                    .map_err(|_| VerificationError::InvalidRequest)?,
                &eqm_domain::SymbolicValueId::new(value.value)
                    .map_err(|_| VerificationError::InvalidRequest)?,
            ))
        })
        .collect::<Result<Vec<_>, VerificationError>>()?;
    profile_values.sort_unstable();
    let mut facts = record
        .facts
        .into_iter()
        .map(|fact| RuntimeFactDto {
            surface: fact.surface,
            dimension: fact.dimension,
            key: fact.key,
            value: match fact.value {
                FactValueV2Dto::Boolean(value) => FactValueDto::Boolean(value),
                FactValueV2Dto::Integer(value) => FactValueDto::Integer(value.get()),
                FactValueV2Dto::Symbol(value) => FactValueDto::Symbol(value),
                FactValueV2Dto::Text(value) => FactValueDto::Text(value),
            },
        })
        .collect::<Vec<_>>();
    facts.sort_by(|left, right| {
        (&left.surface, &left.dimension, &left.key).cmp(&(
            &right.surface,
            &right.dimension,
            &right.key,
        ))
    });
    Ok(RuntimeFactsDto {
        schema: eqm_protocol::RUNTIME_FACTS_SCHEMA.to_string(),
        provider: record.provider,
        subject: EvidenceSubjectDto::from(subject),
        target: record.target,
        profile_values,
        observed_at: record.observed_at.get().to_string(),
        expires_at: record.expires_at.get().to_string(),
        facts,
        producer: record.producer,
        claimed_trust: record.claimed_trust,
        facts_digest: record.facts_digest,
    })
}

impl<'a> VerificationRequest<'a> {
    /// Binds an exact checked v1 evidence original to its typed verification object.
    pub fn for_v1_evidence(
        originals: VerificationOriginals<'a>,
        coordinates: VerificationCoordinates<'a>,
        policy: &'a VerificationPolicy,
    ) -> Result<Self, VerificationError> {
        let record = EvidenceResultDto::decode(originals.payload)
            .map_err(|_| VerificationError::InvalidRequest)?;
        let digest = record
            .result_digest
            .parse()
            .map_err(|_| VerificationError::InvalidRequest)?;
        if coordinates.binding.object != VerificationObject::EvidenceV1(digest)
            || record.subject != EvidenceSubjectDto::from(&coordinates.binding.subject)
            || record.target != coordinates.target.as_str()
            || record.unit != coordinates.coordinate.unit.as_str()
            || !record
                .requirements
                .contains(coordinates.coordinate.requirement.as_str())
            || !record
                .facets
                .contains(&coordinates.coordinate.facet.to_string())
            || coordinates.binding.grouped_subjects.is_some()
        {
            return Err(VerificationError::InvalidRequest);
        }
        let producer = record
            .producer
            .parse()
            .map_err(|_| VerificationError::InvalidRequest)?;
        Self::for_bound_original(originals, coordinates, policy, Some(producer), true)
    }

    /// Binds an exact record digest and protected release subject to the signed original.
    pub fn for_release_record(
        originals: VerificationOriginals<'a>,
        coordinates: VerificationCoordinates<'a>,
        policy: &'a VerificationPolicy,
        expected: &ReleaseSubject,
    ) -> Result<Self, VerificationError> {
        let (_, record) = ReleaseRecordDto::decode(originals.payload)
            .map_err(|_| VerificationError::InvalidRequest)?;
        let subject = &coordinates.binding.subject;
        if coordinates.binding.object != VerificationObject::Release(record.record_digest())
            || &ReleaseSubject::from(&record) != expected
            || &expected.target != coordinates.target
            || &expected.source_commit != subject.source_commit()
            || subject.build_id().map(|value| value.as_str())
                != Some(expected.build_number.as_str())
            || subject.artifact_digest() != Some(expected.artifact_digest)
            || record.released_at() > coordinates.binding.evaluated_at
        {
            return Err(VerificationError::InvalidRequest);
        }
        Self::for_bound_original(
            originals,
            coordinates,
            policy,
            Some(record.producer().clone()),
            false,
        )?
        .with_reference_projection(serde_json::to_vec(&ReleaseRecordDto::from(&record)))
    }

    /// Binds a current v1 or v2 runtime original using its checked subject and facts digest.
    pub fn for_runtime(
        originals: VerificationOriginals<'a>,
        coordinates: VerificationCoordinates<'a>,
        policy: &'a VerificationPolicy,
    ) -> Result<Self, VerificationError> {
        let binding = coordinates.binding;
        let VerificationObject::Runtime(digest) = binding.object else {
            return Err(VerificationError::InvalidRequest);
        };
        let subject = &binding.subject;
        let mut runtime = if let Ok(runtime) = RuntimeFactsV2Dto::from_json(originals.payload) {
            checked_runtime_v2(runtime, subject, digest)?
        } else {
            checked_runtime_v1(originals.payload, subject, digest)?
        };
        let observed = runtime
            .observed_at
            .parse::<UtcInstant>()
            .map_err(|_| VerificationError::InvalidRequest)?;
        let expires = runtime
            .expires_at
            .parse::<UtcInstant>()
            .map_err(|_| VerificationError::InvalidRequest)?;
        if runtime.target != coordinates.target.as_str()
            || !(observed..expires).contains(&binding.evaluated_at)
        {
            return Err(VerificationError::InvalidRequest);
        }
        let producer = runtime
            .producer
            .parse()
            .map_err(|_| VerificationError::InvalidRequest)?;
        runtime.observed_at = observed.to_string();
        runtime.expires_at = expires.to_string();
        Self::for_bound_original(originals, coordinates, policy, Some(producer), true)?
            .with_reference_projection(serde_json::to_vec(&runtime))
    }

    /// Checks a complete candidate manifest against the protected grouped assignments.
    pub fn for_candidate_manifest(
        originals: VerificationOriginals<'a>,
        coordinates: VerificationCoordinates<'a>,
        policy: &'a VerificationPolicy,
    ) -> Result<Self, VerificationError> {
        let checked = CheckedSubjectManifestV2::from_bytes(originals.payload)
            .map_err(|_| VerificationError::InvalidRequest)?;
        let binding = coordinates.binding;
        let expected = &binding
            .grouped_subjects
            .as_ref()
            .ok_or(VerificationError::InvalidRequest)?
            .subjects;
        if binding.object != VerificationObject::Candidate(checked.digest().as_digest())
            || checked.record().id != expected.id().as_str()
            || checked.record().revision.get() != expected.revision().get()
        {
            return Err(VerificationError::InvalidRequest);
        }
        let axes = expected
            .assignments()
            .iter()
            .map(|assignment| {
                let configuration = match (
                    assignment.target_configuration(),
                    assignment.provider_configuration(),
                ) {
                    (Some(target), None) => ExpectedSubjectConfiguration::Target(target),
                    (None, Some(provider)) => ExpectedSubjectConfiguration::Provider(provider),
                    _ => return Err(VerificationError::InvalidRequest),
                };
                Ok((
                    assignment.occurrence().clone(),
                    ExpectedSubjectAxis {
                        repository: assignment.repository().clone(),
                        source_commit: assignment.source_commit().clone(),
                        source_content_digest: assignment.source_content(),
                        configuration,
                        build_id: assignment.build_id().cloned(),
                        artifact_digest: assignment.artifact_digest(),
                    },
                ))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let context =
            ExpectedSubjectContext::new(axes).map_err(|_| VerificationError::InvalidRequest)?;
        match_subjects(&checked, &context, SubjectMatchMode::Completeness)
            .map_err(|_| VerificationError::InvalidRequest)?;
        Self::for_bound_original(originals, coordinates, policy, None, false)
    }

    /// Binds an inventory original to its locked-adapter observation and exact subject.
    pub fn for_inventory(
        originals: VerificationOriginals<'a>,
        coordinates: VerificationCoordinates<'a>,
        policy: &'a VerificationPolicy,
        observation: &InventoryObservation,
    ) -> Result<Self, VerificationError> {
        let mut inventory = InventoryDto::from_json(originals.payload)
            .map_err(|_| VerificationError::InvalidRequest)?;
        let digest = inventory
            .inventory_digest
            .parse()
            .map_err(|_| VerificationError::InvalidRequest)?;
        if observation.inventory() != Some(&inventory)
            || coordinates.binding.object != VerificationObject::Inventory(digest)
            || inventory.subject != EvidenceSubjectDto::from(&coordinates.binding.subject)
            || inventory.target != coordinates.target.as_str()
        {
            return Err(VerificationError::InvalidRequest);
        }
        let generated = inventory
            .generated_at
            .parse::<UtcInstant>()
            .map_err(|_| VerificationError::InvalidRequest)?;
        let limits = FreshnessLimits {
            maximum_age: coordinates
                .identities
                .universe()
                .obligations()
                .get(coordinates.coordinate)
                .ok_or(VerificationError::InvalidRequest)?
                .strength
                .maximum_age,
            future_skew: DurationMillis::new(1).map_err(|_| VerificationError::InvalidRequest)?,
        };
        if generated > coordinates.binding.evaluated_at
            || classify_observation_age(generated, coordinates.binding.evaluated_at, limits)
                != ObservationAge::WithinLimits
        {
            return Err(VerificationError::InvalidRequest);
        }
        inventory.generated_at = generated.to_string();
        Self::for_bound_original(originals, coordinates, policy, None, true)?
            .with_reference_projection(serde_json::to_vec(&inventory))
    }
}
