//! Validation of an exact promotion and receipt of the completed operation.

mod enforcement;
mod transformation;
pub use enforcement::{
    EnforcedReleasePromotion, PromotionValidation, ReleaseEnforcement, ReleaseEnforcementApproval,
    ReleaseEnforcementConfiguration, ReleaseEnforcementError,
};
pub use transformation::{
    ConsumedTransformedReleaseAuthorization, ReleaseTransformationError,
    ReleaseTransformationPolicy, ReleaseTransformationPolicyIdentity,
    ReleaseTransformationProofReference, ValidatedTransformedReleasePromotion,
    consume_transformed_release_authorization, validate_transformed_release_promotion,
};

use super::IssuedReleaseAuthorization;
use eqm_domain::{
    RawObjectDigest, ReleaseAuthorizationRecord, ReleaseAuthorizationRequestInput, ReleaseChannel,
    ReleasePromotionArtifact, SelectorText, Sha256Digest, UtcInstantV2,
};
use eqm_protocol::{
    CheckedReleaseAuthorizationRecordV2, CheckedReleasePromotionReceiptV2,
    ReleasePromotionReceiptInput,
};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Exact operation facts supplied independently by the trusted deployment integration.
#[derive(Debug)]
pub struct ReleasePromotionFacts {
    /// Identity of the operation in the deployment integration.
    pub promotion: SelectorText,
    /// Complete set of occurrence/artifact pairs for the operation.
    pub artifacts: Vec<ReleasePromotionArtifact>,
    /// Destination selected by the deployment integration.
    pub destination: SelectorText,
    /// Release channel selected by the deployment integration.
    pub channel: ReleaseChannel,
}

/// The completed operation as independently observed by the trusted integration.
#[derive(Debug)]
pub struct ObservedReleasePromotion {
    /// Facts from the completed operation.
    pub facts: ReleasePromotionFacts,
    /// Actual operation time from the deployment integration.
    pub promoted_at: UtcInstantV2,
    /// Raw identity of the exact v1 release record observed for this operation.
    pub release_record_original: RawObjectDigest,
}

/// Proof that an exact proposed operation matched an issued authorization at
/// the pre-promotion boundary. Receipt creation requires a completed observation.
///
/// ```compile_fail
/// use eqm_application::release::{IssuedReleaseAuthorization, ValidatedReleasePromotion};
/// fn bypass(issued: &IssuedReleaseAuthorization, validated_at: eqm_domain::UtcInstantV2) {
///     let _ = ValidatedReleasePromotion { issued, validated_at };
/// }
/// ```
#[derive(Debug)]
pub struct ValidatedReleasePromotion<'a> {
    issued: &'a IssuedReleaseAuthorization,
    validated_at: UtcInstantV2,
}

/// Proof that a completed operation matched an issued authorization.
/// Wire receipts remain claims when read back and cannot construct this proof.
///
/// ```compile_fail
/// use eqm_application::release::ConsumedReleaseAuthorization;
/// fn bypass(receipt: eqm_protocol::CheckedReleasePromotionReceiptV2, readiness: eqm_domain::Sha256Digest) {
///     let _ = ConsumedReleaseAuthorization { receipt, readiness };
/// }
/// ```
///
/// ```compile_fail
/// use eqm_application::release::ConsumedReleaseAuthorization;
/// fn bypass(bytes: &str) -> serde_json::Result<ConsumedReleaseAuthorization> {
///     serde_json::from_str(bytes)
/// }
/// ```
#[derive(Debug)]
pub struct ConsumedReleaseAuthorization {
    receipt: CheckedReleasePromotionReceiptV2,
    readiness: Sha256Digest,
}

impl ConsumedReleaseAuthorization {
    /// Returns the canonical receipt describing the completed operation.
    #[must_use]
    pub const fn receipt(&self) -> &CheckedReleasePromotionReceiptV2 {
        &self.receipt
    }

    /// Exact readiness decision whose issued authorization was consumed.
    #[must_use]
    pub const fn readiness_decision(&self) -> Sha256Digest {
        self.readiness
    }
}

/// The proposed or completed promotion does not match the issued authorization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseAuthorizationConsumptionError {
    /// The operation identity differs from the planned promotion.
    Promotion,
    /// The actual artifacts differ or contain a repeated occurrence.
    Artifacts,
    /// The actual destination differs from the approved destination.
    Destination,
    /// The actual channel differs from the approved channel.
    Channel,
    /// The clock predates issuance, exceeds validity, or the operation predates validation.
    Time,
    /// The checked receipt could not be encoded.
    Receipt,
}

impl Display for ReleaseAuthorizationConsumptionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Promotion => "actual promotion differs from the authorized operation",
            Self::Artifacts => "actual promotion artifacts differ from the authorized set",
            Self::Destination => "actual promotion destination differs from the authorization",
            Self::Channel => "actual promotion channel differs from the authorization",
            Self::Time => "promotion time is outside the validated authorization interval",
            Self::Receipt => "checked promotion receipt could not be encoded",
        })
    }
}

impl Error for ReleaseAuthorizationConsumptionError {}

/// Validates an exact operation at its pre-promotion boundary. The trusted
/// deployment caller supplies the operation facts and its current time.
///
/// ```compile_fail
/// use eqm_application::release::{
///     BoundReleaseAuthorizationRecord, ReleasePromotionFacts, validate_release_promotion,
/// };
/// fn bypass(bound: &BoundReleaseAuthorizationRecord<'_>, facts: &ReleasePromotionFacts, now: eqm_domain::UtcInstantV2) {
///     let _ = validate_release_promotion(bound, facts, now);
/// }
/// ```
pub fn validate_release_promotion<'a>(
    issued: &'a IssuedReleaseAuthorization,
    facts: &ReleasePromotionFacts,
    now: UtcInstantV2,
) -> Result<ValidatedReleasePromotion<'a>, ReleaseAuthorizationConsumptionError> {
    let record = issued.record().record();
    validate_promotion_time(record, now)?;
    checked_promotion_artifacts(record.terms(), facts)?;
    Ok(ValidatedReleasePromotion {
        issued,
        validated_at: now,
    })
}

/// Checks the completed operation against the validated promotion and emits its receipt.
///
/// Successfully checking the same authorization and operation facts yields the
/// same receipt. The deployment integration owns durable operation identity,
/// concurrency and idempotence. This function performs no deployment or writes.
///
/// ```compile_fail
/// use eqm_application::release::{
///     IssuedReleaseAuthorization, ObservedReleasePromotion, consume_release_authorization,
/// };
/// fn bypass(issued: &IssuedReleaseAuthorization, observed: &ObservedReleasePromotion) {
///     let _ = consume_release_authorization(issued, observed);
/// }
/// ```
pub fn consume_release_authorization(
    validated: &ValidatedReleasePromotion<'_>,
    observed: &ObservedReleasePromotion,
) -> Result<ConsumedReleaseAuthorization, ReleaseAuthorizationConsumptionError> {
    let authorization = validated.issued.record();
    validate_observation_time(
        authorization.record(),
        validated.validated_at,
        observed.promoted_at,
    )?;
    let artifacts = checked_promotion_artifacts(authorization.record().terms(), &observed.facts)?;
    completed_promotion(authorization, observed, artifacts)
}

fn completed_promotion(
    authorization: &CheckedReleaseAuthorizationRecordV2,
    observed: &ObservedReleasePromotion,
    artifacts: Vec<ReleasePromotionArtifact>,
) -> Result<ConsumedReleaseAuthorization, ReleaseAuthorizationConsumptionError> {
    let facts = &observed.facts;
    let receipt = CheckedReleasePromotionReceiptV2::from_promotion(ReleasePromotionReceiptInput {
        authorization: authorization.digest().as_digest(),
        promotion: facts.promotion.clone(),
        artifacts,
        destination: facts.destination.clone(),
        channel: facts.channel,
        promoted_at: observed.promoted_at,
        release_record_original: observed.release_record_original.as_digest(),
    })
    .map_err(|_| ReleaseAuthorizationConsumptionError::Receipt)?;
    Ok(ConsumedReleaseAuthorization {
        receipt,
        readiness: authorization.record().terms().decision,
    })
}

fn validate_observation_time(
    record: &ReleaseAuthorizationRecord,
    validated_at: UtcInstantV2,
    promoted_at: UtcInstantV2,
) -> Result<(), ReleaseAuthorizationConsumptionError> {
    validate_promotion_time(record, promoted_at)?;
    if promoted_at < validated_at {
        return Err(ReleaseAuthorizationConsumptionError::Time);
    }
    Ok(())
}

fn validate_promotion_time(
    record: &ReleaseAuthorizationRecord,
    at: UtcInstantV2,
) -> Result<(), ReleaseAuthorizationConsumptionError> {
    let terms = record.terms();
    if at < record.issued_at() || at < terms.valid_from || at >= terms.valid_until {
        return Err(ReleaseAuthorizationConsumptionError::Time);
    }
    Ok(())
}

fn checked_promotion_artifacts(
    terms: &ReleaseAuthorizationRequestInput,
    facts: &ReleasePromotionFacts,
) -> Result<Vec<ReleasePromotionArtifact>, ReleaseAuthorizationConsumptionError> {
    let artifacts = ordered_promotion_artifacts(terms, facts)?;
    if artifacts != terms.artifacts {
        return Err(ReleaseAuthorizationConsumptionError::Artifacts);
    }
    Ok(artifacts)
}

fn ordered_promotion_artifacts(
    terms: &ReleaseAuthorizationRequestInput,
    facts: &ReleasePromotionFacts,
) -> Result<Vec<ReleasePromotionArtifact>, ReleaseAuthorizationConsumptionError> {
    use ReleaseAuthorizationConsumptionError::{Artifacts, Channel, Destination, Promotion};

    if facts.promotion != terms.promotion {
        return Err(Promotion);
    }
    if facts.destination != terms.destination {
        return Err(Destination);
    }
    if facts.channel != terms.channel {
        return Err(Channel);
    }
    if facts.artifacts.len() != terms.artifacts.len() {
        return Err(Artifacts);
    }
    let mut artifacts = facts.artifacts.clone();
    artifacts.sort_unstable_by(|left, right| left.occurrence.cmp(&right.occurrence));
    if artifacts
        .iter()
        .zip(&terms.artifacts)
        .any(|(actual, approved)| actual.occurrence != approved.occurrence)
    {
        return Err(Artifacts);
    }
    Ok(artifacts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eqm_domain::{
        OccurrenceId, ReleaseAuthorizationRequest, ReleaseAuthorizationSubjectClaim,
        ReleaseAuthorizationSubjectConfigurationClaim, ReleaseAuthorizationSubjectManifest,
        Revision,
    };
    use eqm_protocol::CheckedReleaseAuthorizationRecordV2;

    fn artifact(occurrence: &str) -> Result<ReleasePromotionArtifact, Box<dyn Error>> {
        Ok(ReleasePromotionArtifact {
            occurrence: OccurrenceId::new(occurrence)?,
            artifact: Sha256Digest::hash_content(b"identical artifact at distinct occurrences"),
        })
    }

    // Constructs only a local test carrier to isolate the pure comparison.
    // The existing lifecycle fixture supplies actual checked application issuance.
    fn issued(valid_from: &str) -> Result<IssuedReleaseAuthorization, Box<dyn Error>> {
        let identity = Sha256Digest::hash_content(b"synthetic binding");
        let artifacts = vec![artifact("first")?, artifact("second")?];
        let claim = |artifact: &ReleasePromotionArtifact| {
            Ok::<_, Box<dyn Error>>(ReleaseAuthorizationSubjectClaim {
                occurrence: artifact.occurrence.clone(),
                repository: "https://example.com/fixture".parse()?,
                source_commit: "a".repeat(40).parse()?,
                source_content: identity,
                configuration: ReleaseAuthorizationSubjectConfigurationClaim::Target(identity),
                build_id: SelectorText::new("fixture-build")?,
                artifact: artifact.artifact,
            })
        };
        let terms = ReleaseAuthorizationRequestInput {
            decision: identity,
            readiness_context: identity,
            authority: identity,
            evaluator_receipt: identity,
            policy_selection: identity,
            trust_configuration: identity,
            subjects: ReleaseAuthorizationSubjectManifest::new(
                SelectorText::new("fixture")?,
                Revision::new(1)?,
                artifacts.iter().map(claim).collect::<Result<Vec<_>, _>>()?,
            )?,
            artifacts,
            promotion: SelectorText::new("operation-1")?,
            destination: SelectorText::new("isolated")?,
            channel: ReleaseChannel::Internal,
            valid_from: valid_from.parse()?,
            valid_until: "2026-12-22T00:00:04Z".parse()?,
            allowed_deviations: Vec::new(),
        };
        let record = ReleaseAuthorizationRecord::new(
            ReleaseAuthorizationRequest::new(terms)?,
            identity,
            identity,
            "2026-12-22T00:00:02Z".parse()?,
        )?;
        Ok(IssuedReleaseAuthorization {
            record: CheckedReleaseAuthorizationRecordV2::from_record(&record)?,
            readiness_at: "2026-12-22T00:00:00Z".parse()?,
            evaluator: crate::authority::EvaluatorIdentity {
                program: crate::authority::AuthorityProgram {
                    identity: "producer://release/fixture/evaluator".parse()?,
                    artifact: identity,
                },
                version: SelectorText::new("fixture-version")?,
                configuration: identity,
            },
        })
    }

    fn enforcement_configuration(
        issued: &IssuedReleaseAuthorization,
    ) -> Result<ReleaseEnforcementConfiguration, Box<dyn Error>> {
        let terms = issued.record().record().terms();
        Ok(ReleaseEnforcementConfiguration {
            environment: SelectorText::new("fixture-environment")?,
            deployment: crate::authority::AuthorityProgram {
                identity: "producer://release/fixture/deployment".parse()?,
                artifact: Sha256Digest::hash_content(b"fixture deployment"),
            },
            evaluator: issued.evaluator.clone(),
            authority: terms.authority,
            policy_selection: terms.policy_selection,
            trust_configuration: terms.trust_configuration,
            destination: terms.destination.clone(),
            channel: terms.channel,
            transformation_policy: None,
        })
    }

    fn facts() -> Result<ReleasePromotionFacts, Box<dyn Error>> {
        Ok(ReleasePromotionFacts {
            promotion: SelectorText::new("operation-1")?,
            artifacts: vec![artifact("second")?, artifact("first")?],
            destination: SelectorText::new("isolated")?,
            channel: ReleaseChannel::Internal,
        })
    }

    fn observed() -> Result<ObservedReleasePromotion, Box<dyn Error>> {
        Ok(ObservedReleasePromotion {
            facts: facts()?,
            promoted_at: "2026-12-22T00:00:03Z".parse()?,
            release_record_original: RawObjectDigest::hash_content(b"independent release original"),
        })
    }

    #[test]
    fn promotion_requires_exact_protected_activation_and_returns_to_shadow()
    -> Result<(), Box<dyn Error>> {
        use ReleaseEnforcementError::{Approval, Authorization, Configuration, Promotion, Shadow};

        let issued = issued("2026-12-22T00:00:03Z")?;
        let configuration = enforcement_configuration(&issued)?;
        let approved_identity = Sha256Digest::hash_content(b"independent fixture approval");
        let approval =
            ReleaseEnforcementApproval::from_operator(configuration.clone(), approved_identity);
        let actual = observed()?;
        let at = actual.promoted_at;
        let proof = validate_release_promotion(&issued, &actual.facts, at)?;
        let validation = PromotionValidation::Exact(&proof);
        let mut gate = ReleaseEnforcement::default();
        assert_eq!(
            gate.admit_promotion(&configuration, validation, &actual.facts, at)
                .err(),
            Some(Shadow)
        );
        let wrong_environment = ReleaseEnforcementConfiguration {
            environment: SelectorText::new("different-environment")?,
            ..configuration.clone()
        };
        assert_eq!(
            gate.activate(&wrong_environment, approval.clone()),
            Err(Configuration)
        );
        assert_eq!(
            gate.admit_promotion(&configuration, validation, &actual.facts, at)
                .err(),
            Some(Shadow)
        );
        gate.activate(&configuration, approval.clone())?;
        let admission = gate.admit_promotion(&configuration, validation, &actual.facts, at)?;
        assert_eq!(admission.approval(), approved_identity);
        assert_eq!(
            admission.authorization(),
            issued.record().digest().as_digest()
        );
        assert_eq!(admission.facts().promotion, actual.facts.promotion);
        assert_eq!(admission.admitted_at(), at);
        assert_eq!(
            gate.admit_promotion(&wrong_environment, validation, &actual.facts, at)
                .err(),
            Some(Configuration)
        );
        let mut changed = facts()?;
        changed.artifacts[0].artifact = Sha256Digest::hash_content(b"unexpected output");
        assert_eq!(
            gate.admit_promotion(&configuration, validation, &changed, at)
                .err(),
            Some(Promotion(ReleaseAuthorizationConsumptionError::Artifacts))
        );
        assert_eq!(
            gate.admit_promotion(
                &configuration,
                validation,
                &actual.facts,
                "2026-12-22T00:00:04Z".parse()?,
            )
            .err(),
            Some(Promotion(ReleaseAuthorizationConsumptionError::Time))
        );
        let other_approval = ReleaseEnforcementApproval::from_operator(
            configuration.clone(),
            Sha256Digest::hash_content(b"another approval"),
        );
        assert_eq!(gate.revert(&other_approval), Err(Approval));
        assert_eq!(gate.activate(&configuration, other_approval), Err(Approval));
        assert!(
            gate.admit_promotion(&configuration, validation, &actual.facts, at)
                .is_ok()
        );
        gate.revert(&approval)?;
        assert_eq!(
            gate.admit_promotion(&configuration, validation, &actual.facts, at)
                .err(),
            Some(Shadow)
        );

        let foreign_evaluator = crate::authority::EvaluatorIdentity {
            configuration: Sha256Digest::hash_content(b"other evaluator configuration"),
            ..configuration.evaluator.clone()
        };
        for foreign in [
            ReleaseEnforcementConfiguration {
                evaluator: foreign_evaluator,
                ..configuration.clone()
            },
            ReleaseEnforcementConfiguration {
                trust_configuration: Sha256Digest::hash_content(b"other trust configuration"),
                ..configuration.clone()
            },
            ReleaseEnforcementConfiguration {
                destination: SelectorText::new("foreign")?,
                ..configuration.clone()
            },
        ] {
            let foreign_approval = ReleaseEnforcementApproval::from_operator(
                foreign.clone(),
                Sha256Digest::hash_content(b"foreign independently approved deployment"),
            );
            gate.activate(&foreign, foreign_approval.clone())?;
            assert_eq!(
                gate.admit_promotion(&foreign, validation, &actual.facts, at)
                    .err(),
                Some(Authorization)
            );
            gate.revert(&foreign_approval)?;
        }
        Ok(())
    }

    #[test]
    fn exact_consumption_records_both_occurrences_and_replays_deterministically()
    -> Result<(), Box<dyn Error>> {
        let issued = issued("2026-12-22T00:00:03Z")?;
        let mut observed = observed()?;
        let validated = validate_release_promotion(&issued, &facts()?, observed.promoted_at)?;
        let consumption = consume_release_authorization(&validated, &observed)?;
        let receipt = consumption.receipt();
        assert_eq!(
            receipt.receipt().authorization,
            issued.record().digest().as_digest()
        );
        assert_eq!(
            receipt.receipt().release_record_original,
            observed.release_record_original.as_digest()
        );
        assert_eq!(
            receipt.receipt().artifacts,
            issued.record().record().terms().artifacts
        );
        assert_eq!(receipt.receipt().promoted_at, observed.promoted_at);
        observed.facts.artifacts.reverse();
        let replay = consume_release_authorization(&validated, &observed)?;
        assert_eq!(replay.receipt().digest(), receipt.digest());
        assert_eq!(replay.receipt().raw_bytes(), receipt.raw_bytes());
        Ok(())
    }

    #[test]
    fn both_boundaries_reject_foreign_operation_artifacts_destination_and_channel()
    -> Result<(), Box<dyn Error>> {
        use ReleaseAuthorizationConsumptionError::{Artifacts, Channel, Destination, Promotion};
        let issued = issued("2026-12-22T00:00:03Z")?;
        let now = observed()?.promoted_at;
        let validated = validate_release_promotion(&issued, &facts()?, now)?;
        let mut changed_digest = artifact("second")?;
        changed_digest.artifact = Sha256Digest::hash_content(b"substituted bytes");
        for (actual, reason) in [
            (
                ReleasePromotionFacts {
                    promotion: SelectorText::new("operation-2")?,
                    ..facts()?
                },
                Promotion,
            ),
            (
                ReleasePromotionFacts {
                    destination: SelectorText::new("foreign")?,
                    ..facts()?
                },
                Destination,
            ),
            (
                ReleasePromotionFacts {
                    channel: ReleaseChannel::Beta,
                    ..facts()?
                },
                Channel,
            ),
            (
                ReleasePromotionFacts {
                    artifacts: vec![artifact("first")?, changed_digest],
                    ..facts()?
                },
                Artifacts,
            ),
            (
                ReleasePromotionFacts {
                    artifacts: vec![artifact("first")?, artifact("first")?],
                    ..facts()?
                },
                Artifacts,
            ),
            (
                ReleasePromotionFacts {
                    artifacts: vec![artifact("third")?, artifact("first")?],
                    ..facts()?
                },
                Artifacts,
            ),
            (
                ReleasePromotionFacts {
                    artifacts: vec![artifact("first")?],
                    ..facts()?
                },
                Artifacts,
            ),
            (
                ReleasePromotionFacts {
                    artifacts: vec![artifact("first")?, artifact("second")?, artifact("third")?],
                    ..facts()?
                },
                Artifacts,
            ),
        ] {
            assert_eq!(
                validate_release_promotion(&issued, &actual, now).err(),
                Some(reason)
            );
            let observed = ObservedReleasePromotion {
                facts: actual,
                ..observed()?
            };
            assert_eq!(
                consume_release_authorization(&validated, &observed).err(),
                Some(reason)
            );
        }
        Ok(())
    }

    #[test]
    fn requires_both_instants_in_the_issued_interval_and_observation_after_validation()
    -> Result<(), Box<dyn Error>> {
        use ReleaseAuthorizationConsumptionError::Time;
        let later_start = issued("2026-12-22T00:00:03Z")?;
        let earlier_start = issued("2026-12-22T00:00:01Z")?;
        let facts = facts()?;
        for (issued, time) in [
            (&earlier_start, "2026-12-22T00:00:01Z"), // Before issuance.
            (&later_start, "2026-12-22T00:00:02Z"),   // Before validity.
            (&later_start, "2026-12-22T00:00:04Z"),   // At expiration.
        ] {
            assert_eq!(
                validate_release_promotion(issued, &facts, time.parse()?).err(),
                Some(Time)
            );
        }
        let validated =
            validate_release_promotion(&earlier_start, &facts, "2026-12-22T00:00:03Z".parse()?)?;
        let mut actual = observed()?;
        assert!(consume_release_authorization(&validated, &actual).is_ok());
        for time in ["2026-12-22T00:00:02.999Z", "2026-12-22T00:00:04Z"] {
            actual.promoted_at = time.parse()?;
            assert_eq!(
                consume_release_authorization(&validated, &actual).err(),
                Some(Time)
            );
        }
        Ok(())
    }

    #[test]
    fn transformation_proofs_cover_each_changed_occurrence_once() -> Result<(), Box<dyn Error>> {
        use eqm_protocol::{
            ARTIFACT_TRANSFORMATION_DSSE_PAYLOAD_TYPE, ArtifactTransformationInput,
            CheckedArtifactTransformationV2,
        };
        use sigstore_verify::crypto::{KeyPair, VerificationKey};
        use sigstore_verify::types::{DsseEnvelope, DsseSignature, KeyId, PayloadBytes, pae};

        let issued = issued("2026-12-22T00:00:03Z")?;
        let mut actual = observed()?;
        let key = KeyPair::generate_ecdsa_p256()?;
        let transformer = SelectorText::new("fixture.packager")?;
        let recipe_digest = Sha256Digest::hash_content(b"fixture recipe");
        let policy = ReleaseTransformationPolicy::from_operator(
            transformer.clone(),
            recipe_digest,
            VerificationKey::from_spki(&key.public_key_der()?)?,
        )?;
        let input = artifact("first")?.artifact;
        let output = Sha256Digest::hash_content(b"packaged artifact");
        let claim =
            |key: &KeyPair, occurrence, output_artifact| -> Result<Vec<u8>, Box<dyn Error>> {
                let checked = CheckedArtifactTransformationV2::from_transformation(
                    ArtifactTransformationInput {
                        authorization: issued.record().digest().as_digest(),
                        occurrence: OccurrenceId::new(occurrence)?,
                        input_artifact: input,
                        output_artifact,
                        transformer: transformer.clone(),
                        recipe_digest,
                        transformed_at: "2026-12-22T00:00:01Z".parse()?,
                    },
                )?;
                let payload = checked.payload_bytes();
                let content_type = ARTIFACT_TRANSFORMATION_DSSE_PAYLOAD_TYPE;
                let signature = key.sign(&pae(content_type, payload))?;
                let envelope = DsseEnvelope::new(
                    content_type,
                    PayloadBytes::from_bytes(payload),
                    DsseSignature::new(signature, KeyId::new("fixture-key")),
                );
                Ok(serde_json::to_vec(&envelope)?)
            };
        let first = claim(&key, "first", output)?;
        let unchanged = claim(&key, "second", input)?;
        let now = actual.promoted_at;
        actual.facts.artifacts[1].artifact = output;
        let admit = |facts: &ReleasePromotionFacts, envelopes: &[&[u8]]| {
            validate_transformed_release_promotion(&issued, facts, now, &policy, envelopes)
        };
        let permit = admit(&actual.facts, &[&first])?;
        let configuration = ReleaseEnforcementConfiguration {
            transformation_policy: Some(policy.identity().clone()),
            ..enforcement_configuration(&issued)?
        };
        let mut gate = ReleaseEnforcement::default();
        let validation = PromotionValidation::Transformed(&permit);
        assert_eq!(
            gate.admit_promotion(&configuration, validation, &actual.facts, now)
                .err(),
            Some(ReleaseEnforcementError::Shadow)
        );
        gate.activate(
            &configuration,
            ReleaseEnforcementApproval::from_operator(
                configuration.clone(),
                Sha256Digest::hash_content(b"transformation fixture approval"),
            ),
        )?;
        assert!(
            gate.admit_promotion(&configuration, validation, &actual.facts, now)
                .is_ok()
        );
        assert_eq!(
            gate.admit_promotion(&configuration, validation, &facts()?, now)
                .err(),
            Some(ReleaseEnforcementError::Promotion(
                ReleaseAuthorizationConsumptionError::Artifacts
            ))
        );
        let other_key = KeyPair::generate_ecdsa_p256()?;
        let other_policy = ReleaseTransformationPolicy::from_operator(
            transformer.clone(),
            recipe_digest,
            VerificationKey::from_spki(&other_key.public_key_der()?)?,
        )?;
        let other_proof = claim(&other_key, "first", output)?;
        let other_permit = validate_transformed_release_promotion(
            &issued,
            &actual.facts,
            now,
            &other_policy,
            &[&other_proof],
        )?;
        assert_eq!(
            gate.admit_promotion(
                &configuration,
                PromotionValidation::Transformed(&other_permit),
                &actual.facts,
                now,
            )
            .err(),
            Some(ReleaseEnforcementError::TransformationPolicy)
        );
        let consumed = consume_transformed_release_authorization(&permit, &actual)?;
        let [reference] = consumed.proof_references() else {
            return Err("expected exactly one verified transformation reference".into());
        };
        assert_eq!(reference.occurrence.as_str(), "first");
        assert_eq!(reference.envelope, RawObjectDigest::hash_content(&first));
        assert_eq!(reference.recipe_digest, recipe_digest);
        assert_eq!(consumed.receipt().receipt().artifacts[1].artifact, input);
        assert_eq!(
            admit(&actual.facts, &[&unchanged]).err(),
            Some(ReleaseTransformationError::ProofSet)
        );
        let second_output = Sha256Digest::hash_content(b"second packaged artifact");
        let second = claim(&key, "second", second_output)?;
        actual.facts.artifacts[0].artifact = second_output;
        let permit = admit(&actual.facts, &[&second, &first])?;
        let consumed = consume_transformed_release_authorization(&permit, &actual)?;
        let first_occurrence = OccurrenceId::new("first")?;
        let second_occurrence = OccurrenceId::new("second")?;
        assert_eq!(
            consumed.receipt().receipt().artifacts,
            [
                ReleasePromotionArtifact {
                    occurrence: first_occurrence.clone(),
                    artifact: output,
                },
                ReleasePromotionArtifact {
                    occurrence: second_occurrence.clone(),
                    artifact: second_output,
                },
            ]
        );
        assert_eq!(
            consumed.proof_references(),
            [
                ReleaseTransformationProofReference {
                    occurrence: first_occurrence,
                    input,
                    output,
                    envelope: RawObjectDigest::hash_content(&first),
                    recipe_digest,
                },
                ReleaseTransformationProofReference {
                    occurrence: second_occurrence,
                    input,
                    output: second_output,
                    envelope: RawObjectDigest::hash_content(&second),
                    recipe_digest,
                },
            ]
        );
        assert_eq!(
            admit(&actual.facts, &[&first, &first]).err(),
            Some(ReleaseTransformationError::ProofSet)
        );
        Ok(())
    }
}
