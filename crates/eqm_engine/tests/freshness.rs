//! Exact freshness-key and injected-clock fixtures.

use eqm_domain::{
    DimensionId, DurationMillis, EvidenceScopeSubject, EvidenceSubject, ProfileId,
    ProfileSelection, Revision, Sha256Digest, SymbolicValueId, TargetId, ToolVersion,
};
use eqm_engine::{
    FreshnessKey, FreshnessLimits, FreshnessMismatch, FreshnessStatus, evaluate_evidence_freshness,
};
use std::collections::BTreeMap;
use std::error::Error;

fn digest(value: u8) -> Sha256Digest {
    Sha256Digest::from_bytes([value; 32])
}

fn limits(maximum_age: u64, future_skew: u64) -> Result<FreshnessLimits, Box<dyn Error>> {
    Ok(FreshnessLimits {
        maximum_age: DurationMillis::new(maximum_age)?,
        future_skew: DurationMillis::new(future_skew)?,
    })
}

fn key() -> Result<FreshnessKey, Box<dyn Error>> {
    Ok(FreshnessKey {
        subject: EvidenceSubject::new(
            "https://github.com/example/project".parse()?,
            digest(1),
            EvidenceScopeSubject::Target(TargetId::new("web")?),
            "a".repeat(40).parse()?,
            None,
            None,
            digest(2),
        ),
        contract_digest: digest(3),
        binding_digest: digest(4),
        evidence_spec_digest: digest(5),
        runner_digest: Some(digest(6)),
        adapter_digest: None,
        policy_digest: digest(7),
        profile_values: BTreeMap::from([(
            ProfileId::new("audience.default")?,
            ProfileSelection::new(
                ProfileId::new("audience.default")?,
                Revision::new(1)?,
                vec![(DimensionId::new("region")?, SymbolicValueId::new("us")?)],
            )?,
        )]),
        target_configuration_digest: digest(2),
        runtime_facts_digest: Some(digest(8)),
        release_record_digest: None,
        trust_config_digest: digest(9),
        producer: "producer://ci/github/run-42".parse()?,
        tool_version: ToolVersion::CURRENT,
    })
}

#[test]
fn unchanged_boundary_is_fresh_and_age_or_future_time_fails() -> Result<(), Box<dyn Error>> {
    let key = key()?;
    let observed = "2026-08-07T12:00:00Z".parse()?;
    let boundary = "2026-08-07T12:01:00Z".parse()?;
    assert_eq!(
        evaluate_evidence_freshness(
            &key,
            &key,
            Some(observed),
            Some(limits(60_000, 0)?),
            boundary,
        )
        .status,
        FreshnessStatus::Fresh
    );
    assert_eq!(
        evaluate_evidence_freshness(
            &key,
            &key,
            Some(observed),
            Some(limits(59_999, 0)?),
            boundary,
        )
        .status,
        FreshnessStatus::Stale
    );
    assert_eq!(
        evaluate_evidence_freshness(
            &key,
            &key,
            Some("2026-08-07T12:05:01Z".parse()?),
            Some(limits(60_000, 100)?),
            observed,
        )
        .status,
        FreshnessStatus::Unknown
    );
    assert_eq!(
        evaluate_evidence_freshness(&key, &key, None, None, boundary).status,
        FreshnessStatus::Unknown
    );
    Ok(())
}

#[test]
fn nanosecond_boundaries_and_historical_evaluation_are_exact() -> Result<(), Box<dyn Error>> {
    let key = key()?;
    let limits = Some(limits(1, 1)?);
    let evaluated_at = "1970-01-01T00:00:00.000000001Z".parse()?;
    let cases = [
        ("1969-12-31T23:59:59.998999999Z", FreshnessStatus::Stale),
        ("1969-12-31T23:59:59.999Z", FreshnessStatus::Stale),
        ("1969-12-31T23:59:59.999000001Z", FreshnessStatus::Fresh),
        ("1969-12-31T23:59:59.999000002Z", FreshnessStatus::Fresh),
        ("1970-01-01T00:00:00.001Z", FreshnessStatus::Fresh),
        ("1970-01-01T00:00:00.001000001Z", FreshnessStatus::Fresh),
        ("1970-01-01T00:00:00.001000002Z", FreshnessStatus::Unknown),
    ];
    for (observed, expected) in cases {
        let report =
            evaluate_evidence_freshness(&key, &key, Some(observed.parse()?), limits, evaluated_at);
        assert_eq!(report.status, expected, "{observed}");
        assert_eq!(report.evaluated_at, evaluated_at);
    }
    let observed_at = Some("1969-12-31T23:59:59.999000001Z".parse()?);
    let later_at = "1970-01-01T00:00:00.000000002Z".parse()?;
    assert_eq!(
        evaluate_evidence_freshness(&key, &key, observed_at, limits, evaluated_at).status,
        FreshnessStatus::Fresh,
    );
    let current = evaluate_evidence_freshness(&key, &key, observed_at, limits, later_at);
    assert_eq!(current.status, FreshnessStatus::Stale);
    assert_eq!(current.evaluated_at, later_at);
    Ok(())
}

#[test]
fn missing_or_future_time_preserves_all_key_mismatches() -> Result<(), Box<dyn Error>> {
    let expected = key()?;
    let mut observed = expected.clone();
    observed.policy_digest = digest(44);
    observed.runner_digest = None;
    let clock = "2026-08-07T12:00:00Z".parse()?;
    let cases = [
        (Some(clock), None),
        (None, Some(limits(60_000, 100)?)),
        (
            Some("2026-08-07T12:00:00.000000001Z".parse()?),
            Some(limits(60_000, 0)?),
        ),
    ];
    for (observed_at, policy) in cases {
        let report = evaluate_evidence_freshness(&observed, &expected, observed_at, policy, clock);
        assert_eq!(report.status, FreshnessStatus::Unknown);
        assert_eq!(
            report.mismatches,
            [FreshnessMismatch::Policy, FreshnessMismatch::Runner].into()
        );
    }
    Ok(())
}

#[test]
fn legacy_leap_second_cannot_alias_the_next_utc_instant() -> Result<(), Box<dyn Error>> {
    let expected = key()?;
    let leap = "2016-12-31T23:59:60Z".parse()?;
    let next = "2017-01-01T00:00:00Z".parse()?;
    let policy = Some(limits(0, 0)?);
    for (observed_at, evaluated_at) in [(leap, next), (next, leap)] {
        let report = evaluate_evidence_freshness(
            &expected,
            &expected,
            Some(observed_at),
            policy,
            evaluated_at,
        );
        assert_eq!(report.status, FreshnessStatus::Unknown);
    }
    Ok(())
}

#[test]
fn every_mutable_semantic_key_axis_is_independently_stale() -> Result<(), Box<dyn Error>> {
    let expected = key()?;
    let observed_at = Some("2026-08-07T12:00:00Z".parse()?);
    let evaluated_at = "2026-08-07T12:00:01Z".parse()?;
    let maximum_age = Some(limits(60_000, 0)?);
    let cases: Vec<(FreshnessMismatch, FreshnessKey)> = vec![
        (FreshnessMismatch::Subject, {
            let mut value = expected.clone();
            value.subject = EvidenceSubject::new(
                "https://github.com/example/project".parse()?,
                digest(1),
                EvidenceScopeSubject::Target(TargetId::new("web")?),
                "b".repeat(40).parse()?,
                None,
                None,
                digest(2),
            );
            value
        }),
        (FreshnessMismatch::Contract, {
            let mut value = expected.clone();
            value.contract_digest = digest(20);
            value
        }),
        (FreshnessMismatch::Binding, {
            let mut value = expected.clone();
            value.binding_digest = digest(20);
            value
        }),
        (FreshnessMismatch::EvidenceSpecification, {
            let mut value = expected.clone();
            value.evidence_spec_digest = digest(20);
            value
        }),
        (FreshnessMismatch::Runner, {
            let mut value = expected.clone();
            value.runner_digest = None;
            value
        }),
        (FreshnessMismatch::Adapter, {
            let mut value = expected.clone();
            value.adapter_digest = Some(digest(20));
            value
        }),
        (FreshnessMismatch::Policy, {
            let mut value = expected.clone();
            value.policy_digest = digest(20);
            value
        }),
        (FreshnessMismatch::Profiles, {
            let mut value = expected.clone();
            value.profile_values.clear();
            value
        }),
        (FreshnessMismatch::TargetConfiguration, {
            let mut value = expected.clone();
            value.target_configuration_digest = digest(20);
            value
        }),
        (FreshnessMismatch::RuntimeFacts, {
            let mut value = expected.clone();
            value.runtime_facts_digest = None;
            value
        }),
        (FreshnessMismatch::ReleaseRecord, {
            let mut value = expected.clone();
            value.release_record_digest = Some(digest(20));
            value
        }),
        (FreshnessMismatch::TrustConfiguration, {
            let mut value = expected.clone();
            value.trust_config_digest = digest(20);
            value
        }),
        (FreshnessMismatch::Producer, {
            let mut value = expected.clone();
            value.producer = "producer://ci/github/run-99".parse()?;
            value
        }),
    ];
    for (axis, observed) in cases {
        let report = evaluate_evidence_freshness(
            &observed,
            &expected,
            observed_at,
            maximum_age,
            evaluated_at,
        );
        assert_eq!(report.status, FreshnessStatus::Stale);
        assert_eq!(
            report.mismatches.into_iter().collect::<Vec<_>>(),
            vec![axis]
        );
    }
    Ok(())
}
