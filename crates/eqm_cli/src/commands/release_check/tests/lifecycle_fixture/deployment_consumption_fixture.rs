//! Synthetic controls for the deployment side of the release lifecycle.

use super::seal_field;
use eqm_application::authority::{AuthorityProgram, ProtectedEvaluatorReceipt};
use eqm_application::release::{
    ConsumedReleaseAuthorization, EnforcedReleasePromotion, IssuedReleaseAuthorization,
    ObservedReleasePromotion, PromotionValidation, ReleaseAuthorizationConsumptionError,
    ReleaseEnforcement, ReleaseEnforcementApproval, ReleaseEnforcementConfiguration,
    ReleaseEnforcementError, ReleasePromotionFacts, ValidatedReleasePromotion,
    consume_release_authorization, validate_release_promotion,
};
use eqm_domain::{
    PolicySelectionDigest, RawObjectDigest, ReleaseChannel, ReleasePromotionArtifact,
    ReleaseRecord, SelectorText, Sha256Digest,
};
use eqm_protocol::{CheckedReleasePromotionReceiptV2, ReleaseRecordDto};
use serde_json::json;
use std::cell::Cell;
use std::error::Error;

pub(super) fn observed_promotion(
    record: &ReleaseRecord,
    original: RawObjectDigest,
) -> Result<ObservedReleasePromotion, Box<dyn Error>> {
    Ok(ObservedReleasePromotion {
        facts: ReleasePromotionFacts {
            promotion: SelectorText::new("fixture.promotion-1")?,
            destination: SelectorText::new("fixture.destination-1")?,
            artifacts: vec![ReleasePromotionArtifact {
                occurrence: "web".parse()?,
                artifact: record.artifact_digest(),
            }],
            channel: record.channel(),
        },
        promoted_at: record.released_at().to_string().parse()?,
        release_record_original: original,
    })
}

fn different_artifact_at_the_same_commit(
    record: &ReleaseRecord,
) -> Result<(ReleaseRecord, RawObjectDigest), Box<dyn Error>> {
    let mut alternate = serde_json::to_value(ReleaseRecordDto::from(record))?;
    alternate["artifact_digest"] = json!(
        Sha256Digest::hash_content(b"substituted same-commit deployment artifact").to_string()
    );
    alternate
        .as_object_mut()
        .ok_or("fixture deployment record")?
        .remove("record_digest");
    seal_field(&mut alternate, "record_digest")?;
    let alternate_bytes = serde_json::to_vec(&alternate)?;
    let (_, alternate) = ReleaseRecordDto::decode(&alternate_bytes)?;
    assert_eq!(alternate.source_commit(), record.source_commit());
    assert_ne!(alternate.artifact_digest(), record.artifact_digest());
    assert_ne!(alternate.record_digest(), record.record_digest());
    Ok((alternate, RawObjectDigest::hash_content(&alternate_bytes)))
}

pub(super) fn assert_promotion_consumption<'a>(
    issued: &'a IssuedReleaseAuthorization,
    deployed: &ReleaseRecord,
    release_record_original: RawObjectDigest,
    evaluator: &ProtectedEvaluatorReceipt,
    policy_selection: PolicySelectionDigest,
) -> Result<(ValidatedReleasePromotion<'a>, ConsumedReleaseAuthorization), Box<dyn Error>> {
    use ReleaseAuthorizationConsumptionError::{Artifacts, Channel, Destination, Promotion, Time};

    let authorization = issued.record();
    let record = authorization.record();
    let terms = record.terms();
    let planned = observed_promotion(deployed, release_record_original)?;
    assert!(record.issued_at() < terms.valid_from);
    assert_eq!(planned.promoted_at, terms.valid_from);
    assert_eq!(planned.facts.channel, ReleaseChannel::Production);
    let configuration = ReleaseEnforcementConfiguration {
        environment: SelectorText::new("fixture.isolated")?,
        deployment: AuthorityProgram {
            identity: "producer://release/fixture/deployment".parse()?,
            artifact: Sha256Digest::hash_content(b"synthetic deployment integration"),
        },
        evaluator: evaluator.identity().clone(),
        authority: evaluator.authority().as_digest(),
        policy_selection: policy_selection.as_digest(),
        trust_configuration: evaluator.trust_configuration().as_digest(),
        destination: SelectorText::new("fixture.destination-1")?,
        channel: ReleaseChannel::Production,
        transformation_policy: None,
    };
    let approval = ReleaseEnforcementApproval::from_operator(
        configuration.clone(),
        Sha256Digest::hash_content(b"independent synthetic deployment approval"),
    );
    let calls = Cell::new(0);
    let complete = |admission: EnforcedReleasePromotion<'_>| {
        assert_eq!(
            admission.authorization(),
            authorization.digest().as_digest()
        );
        assert_eq!(admission.facts().artifacts, planned.facts.artifacts);
        assert_eq!(admission.admitted_at(), planned.promoted_at);
        calls.set(calls.get() + 1);
        observed_promotion(deployed, release_record_original)
    };

    let (alternate, alternate_original) = different_artifact_at_the_same_commit(deployed)?;
    assert_ne!(alternate_original, release_record_original);

    #[derive(Clone, Copy, Debug)]
    enum Control {
        SameCommitDifferentArtifact,
        OmittedArtifact,
        ExtraOccurrence,
        DuplicateOccurrence,
        UnapprovedOccurrence,
        Destination,
        Channel,
        ReplayedForAnotherOperation,
        BeforeIssuance,
        BeforeValidity,
        AtValidityEnd,
    }
    let mut denied = Vec::new();
    for (control, expected) in [
        (Control::SameCommitDifferentArtifact, Artifacts),
        (Control::OmittedArtifact, Artifacts),
        (Control::ExtraOccurrence, Artifacts),
        (Control::DuplicateOccurrence, Artifacts),
        (Control::UnapprovedOccurrence, Artifacts),
        (Control::Destination, Destination),
        (Control::Channel, Channel),
        (Control::ReplayedForAnotherOperation, Promotion),
        (Control::BeforeIssuance, Time),
        (Control::BeforeValidity, Time),
        (Control::AtValidityEnd, Time),
    ] {
        let mut altered = observed_promotion(deployed, release_record_original)?;
        match control {
            Control::SameCommitDifferentArtifact => {
                altered = observed_promotion(&alternate, alternate_original)?
            }
            Control::OmittedArtifact => altered.facts.artifacts.clear(),
            Control::ExtraOccurrence => altered.facts.artifacts.push(ReleasePromotionArtifact {
                occurrence: "fixture_peer".parse()?,
                artifact: deployed.artifact_digest(),
            }),
            Control::DuplicateOccurrence => altered
                .facts
                .artifacts
                .push(altered.facts.artifacts[0].clone()),
            Control::UnapprovedOccurrence => {
                altered.facts.artifacts[0].occurrence = "fixture_peer".parse()?
            }
            Control::Destination => {
                altered.facts.destination = SelectorText::new("fixture.destination-2")?
            }
            Control::Channel => altered.facts.channel = ReleaseChannel::Beta,
            Control::ReplayedForAnotherOperation => {
                altered.facts.promotion = SelectorText::new("fixture.promotion-2")?
            }
            Control::BeforeIssuance => {
                altered.promoted_at = "2026-08-08T00:00:02.999999999Z".parse()?;
                assert!(altered.promoted_at < record.issued_at());
            }
            Control::BeforeValidity => {
                altered.promoted_at = "2026-08-08T00:00:03.999999999Z".parse()?;
                assert!(
                    record.issued_at() < altered.promoted_at
                        && altered.promoted_at < terms.valid_from
                );
            }
            Control::AtValidityEnd => altered.promoted_at = terms.valid_until,
        }
        denied.push((control, altered, expected));
    }
    for (control, altered, expected) in &denied {
        let attempted = validate_release_promotion(issued, &altered.facts, altered.promoted_at);
        let Err(error) = attempted else {
            return Err(format!("unexpected promotion preflight for {control:?}").into());
        };
        assert_eq!(error, *expected, "{control:?}");
    }
    assert_eq!(calls.get(), 0);

    let permit = validate_release_promotion(issued, &planned.facts, planned.promoted_at)?;
    let mut enforcement = ReleaseEnforcement::default();
    let commit = |gate: &ReleaseEnforcement| {
        gate.admit_promotion(
            &configuration,
            PromotionValidation::Exact(&permit),
            &planned.facts,
            planned.promoted_at,
        )
        .map(complete)
    };
    assert!(matches!(
        commit(&enforcement),
        Err(ReleaseEnforcementError::Shadow)
    ));
    assert_eq!(calls.get(), 0);
    enforcement.activate(&configuration, approval.clone())?;
    let actual = commit(&enforcement)??;
    enforcement.revert(&approval)?;
    assert!(matches!(
        commit(&enforcement),
        Err(ReleaseEnforcementError::Shadow)
    ));
    let consumed = consume_release_authorization(&permit, &actual)?;
    let receipt = consumed.receipt();
    let exact = receipt.receipt();
    assert_eq!(consumed.readiness_decision(), terms.decision);
    assert_eq!(exact.authorization, authorization.digest().as_digest());
    assert_eq!(exact.promotion, actual.facts.promotion);
    assert_eq!(exact.artifacts, actual.facts.artifacts);
    assert_eq!(exact.destination, actual.facts.destination);
    assert_eq!(exact.channel, actual.facts.channel);
    assert_eq!(exact.promoted_at, actual.promoted_at);
    assert_eq!(
        exact.release_record_original,
        release_record_original.as_digest()
    );
    assert_eq!(receipt.raw_bytes(), receipt.semantic_bytes());
    let parsed = CheckedReleasePromotionReceiptV2::from_bytes(receipt.raw_bytes())?;
    assert_eq!(&parsed, receipt);
    let repeat = consume_release_authorization(&permit, &actual)?;
    assert_eq!(repeat.receipt().digest(), receipt.digest());
    assert_eq!(repeat.receipt().raw_bytes(), receipt.raw_bytes());

    for (control, altered, expected) in denied {
        let Err(error) = consume_release_authorization(&permit, &altered) else {
            return Err(format!("unexpected promotion completion for {control:?}").into());
        };
        assert_eq!(error, expected, "{control:?}");
    }
    // The observation is inside the authorization window but predates this permit.
    let checked_later = "2026-08-08T00:00:04.000000001Z".parse()?;
    assert!(actual.promoted_at < checked_later && checked_later < terms.valid_until);
    let later_permit = validate_release_promotion(issued, &planned.facts, checked_later)?;
    assert!(matches!(
        consume_release_authorization(&later_permit, &actual),
        Err(Time)
    ));
    assert_eq!(calls.get(), 1);
    Ok((permit, consumed))
}
