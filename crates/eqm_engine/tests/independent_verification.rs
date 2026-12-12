//! Exact verification input and completeness controls.

use eqm_domain::{
    AppVersion, BuildNumber, EvidenceScopeSubject, EvidenceSubject, ObligationDigest,
    ReleaseChannel, ReleaseRecord, SemanticEvidenceDigest, Sha256Digest, TargetId,
    TrustConfigurationDigest, TrustLevel,
};
use eqm_engine::{
    VerificationBinding, VerificationCheck, VerificationDimension, VerificationFacts,
    VerificationObject, VerificationReason, VerificationStatus, assess_independent_verification,
};
use std::collections::BTreeSet;
use std::error::Error;

fn subject(source: &str) -> Result<EvidenceSubject, Box<dyn Error>> {
    Ok(EvidenceSubject::new(
        "https://example.test/product".parse()?,
        Sha256Digest::hash_content(b"repository"),
        EvidenceScopeSubject::Target(TargetId::new("web")?),
        source.repeat(40).parse()?,
        None,
        None,
        Sha256Digest::hash_content(b"target configuration"),
    ))
}

fn fixture() -> Result<VerificationFacts, Box<dyn Error>> {
    Ok(VerificationFacts {
        binding: VerificationBinding {
            object: VerificationObject::Evidence(SemanticEvidenceDigest::hash_content(
                b"assertion",
            )),
            obligation: ObligationDigest::hash_content(b"obligation"),
            subject: subject("a")?,
            grouped_subjects: None,
            trust_configuration: TrustConfigurationDigest::hash_content(b"trust configuration"),
            evaluated_at: "2026-01-02T03:00:00Z".parse()?,
        },
        checks: VerificationDimension::ALL
            .into_iter()
            .map(|dimension| (dimension, VerificationCheck::Passed))
            .collect(),
        effective_trust: Some(TrustLevel::SignedCi),
        source_content: None,
    })
}

#[test]
fn every_dimension_is_mandatory_even_when_other_checks_pass() -> Result<(), Box<dyn Error>> {
    use VerificationReason::{MissingDimension, RejectedDimension};
    let facts = fixture()?;
    for dimension in VerificationDimension::ALL {
        let mut incomplete = facts.clone();
        incomplete.checks.remove(&dimension);
        let assessment = assess_independent_verification(
            &facts.binding,
            Some(&incomplete),
            TrustLevel::SignedCi,
        );
        assert_eq!(
            assessment.status(),
            VerificationStatus::Unknown,
            "{dimension:?}"
        );
        assert_eq!(
            assessment.reasons(),
            &BTreeSet::from([MissingDimension(dimension)])
        );

        let mut rejected = facts.clone();
        rejected
            .checks
            .insert(dimension, VerificationCheck::Rejected);
        let assessment =
            assess_independent_verification(&facts.binding, Some(&rejected), TrustLevel::SignedCi);
        assert_eq!(
            assessment.status(),
            VerificationStatus::Rejected,
            "{dimension:?}"
        );
        assert_eq!(
            assessment.reasons(),
            &BTreeSet::from([RejectedDimension(dimension)])
        );
    }
    let mut mixed = facts.clone();
    mixed
        .checks
        .insert(VerificationDimension::Issuer, VerificationCheck::Rejected);
    mixed.checks.insert(
        VerificationDimension::TemporalEligibility,
        VerificationCheck::Unknown,
    );
    let assessment =
        assess_independent_verification(&facts.binding, Some(&mixed), TrustLevel::SignedCi);
    assert_eq!(assessment.status(), VerificationStatus::Unknown);
    assert_eq!(
        assessment.reasons(),
        &BTreeSet::from([
            RejectedDimension(VerificationDimension::Issuer),
            MissingDimension(VerificationDimension::TemporalEligibility),
        ])
    );
    Ok(())
}

#[test]
fn complete_checked_low_trust_differs_from_unavailable_verification() -> Result<(), Box<dyn Error>>
{
    let mut facts = fixture()?;
    let expected = facts.binding.clone();
    let minimum = TrustLevel::SignedCi;
    let checked = assess_independent_verification(&expected, Some(&facts), minimum);
    assert_eq!(checked.status(), VerificationStatus::MeetsMinimum);
    assert_eq!(checked.binding(), &expected);
    assert_eq!(checked.minimum_trust(), minimum);
    assert!(checked.reasons().is_empty());
    facts.effective_trust = Some(TrustLevel::TrustedCi);
    let insufficient = assess_independent_verification(&expected, Some(&facts), minimum);
    assert_eq!(insufficient.status(), VerificationStatus::Insufficient);
    assert_eq!(
        insufficient.reasons(),
        &BTreeSet::from([VerificationReason::BelowMinimum])
    );
    facts.effective_trust = None;
    let no_level = assess_independent_verification(&expected, Some(&facts), minimum);
    assert_eq!(no_level.status(), VerificationStatus::Unknown);
    assert_eq!(
        no_level.reasons(),
        &BTreeSet::from([VerificationReason::MissingEffectiveTrust])
    );
    let no_facts = assess_independent_verification(&expected, None, minimum);
    assert_eq!(no_facts.status(), VerificationStatus::Unknown);
    assert_eq!(
        no_facts.reasons(),
        &BTreeSet::from([VerificationReason::MissingFacts])
    );
    Ok(())
}

#[test]
fn release_producer_claim_cannot_supply_or_raise_independent_trust() -> Result<(), Box<dyn Error>> {
    let mut facts = fixture()?;
    let release = ReleaseRecord::new(
        TargetId::new("web")?,
        AppVersion::new("1.0.0")?,
        BuildNumber::new("42")?,
        facts.binding.subject.source_commit().clone(),
        Sha256Digest::hash_content(b"fixture artifact"),
        ReleaseChannel::Production,
        facts.binding.evaluated_at,
        "producer://release/fixture/build-42".parse()?,
        TrustLevel::SignedCi,
        Sha256Digest::hash_content(b"fixture release"),
    );
    let mut expected = facts.binding.clone();
    expected.object = VerificationObject::Release(release.record_digest());
    assert_eq!(release.claimed_trust(), TrustLevel::SignedCi);

    let claim_alone = assess_independent_verification(&expected, None, TrustLevel::SignedCi);
    assert_eq!(claim_alone.status(), VerificationStatus::Unknown);
    assert_eq!(
        claim_alone.reasons(),
        &BTreeSet::from([VerificationReason::MissingFacts])
    );

    facts.binding = expected.clone();
    facts.effective_trust = Some(TrustLevel::TrustedCi);
    let checked = assess_independent_verification(&expected, Some(&facts), TrustLevel::SignedCi);
    assert_eq!(checked.status(), VerificationStatus::Insufficient);
    assert_eq!(
        checked.reasons(),
        &BTreeSet::from([VerificationReason::BelowMinimum])
    );
    Ok(())
}

#[test]
fn verification_cannot_be_replayed_for_a_different_binding() -> Result<(), Box<dyn Error>> {
    let facts = fixture()?;
    let base = &facts.binding;
    let digest = SemanticEvidenceDigest::hash_content(b"assertion").as_digest();
    for expected in [
        VerificationBinding {
            object: VerificationObject::Runtime(digest),
            ..base.clone()
        },
        VerificationBinding {
            obligation: ObligationDigest::hash_content(b"other obligation"),
            ..base.clone()
        },
        VerificationBinding {
            subject: subject("b")?,
            ..base.clone()
        },
        VerificationBinding {
            trust_configuration: TrustConfigurationDigest::hash_content(
                b"other trust configuration",
            ),
            ..base.clone()
        },
        VerificationBinding {
            evaluated_at: "2026-01-02T03:00:00.000000001Z".parse()?,
            ..base.clone()
        },
    ] {
        let assessment =
            assess_independent_verification(&expected, Some(&facts), TrustLevel::UntrustedLocal);
        assert_eq!(assessment.status(), VerificationStatus::Unknown);
        assert_eq!(
            assessment.reasons(),
            &BTreeSet::from([VerificationReason::BindingMismatch])
        );
    }
    Ok(())
}
