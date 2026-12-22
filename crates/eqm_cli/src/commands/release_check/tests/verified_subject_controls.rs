use super::{
    checked_release_authority, checked_release_authority_with_observations, each_target_only,
    execute_with_authority, release_fixture_with, release_invocation, rewrite_contract,
};
use eqm_application::{AuthorityError, ProtectedPreparationError};
use eqm_domain::{Sha256Digest, SubjectManifestDigest, UtcInstant};
use eqm_protocol::ReleaseRecordDto;
use serde_json::{Value, json};
use std::error::Error;

#[test]
fn verified_release_subject_must_match_fixed_operator_expectation() -> Result<(), Box<dyn Error>> {
    let now = "2026-08-08T12:00:00Z".parse()?;
    let approved = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
    let approved_authority = checked_release_authority(approved.path(), now)?;
    let expectation = approved_authority
        .configuration
        .release_expectation()
        .ok_or("operator release expectation")?;
    let mut approved_tuple = serde_json::to_value(ReleaseRecordDto::from(&expectation.record))?;
    approved_tuple
        .as_object_mut()
        .ok_or("release record")?
        .remove("record_digest");
    let approved_result = execute_with_authority(
        release_invocation("pass")?,
        approved.path(),
        now,
        &approved_authority,
    )?;
    assert_eq!(
        approved_result.exit_code, 0,
        "{}",
        approved_result.payload.json
    );

    for (axis, replacement) in [
        (
            "artifact_digest",
            json!(Sha256Digest::hash_content(b"different fixture artifact").to_string()),
        ),
        ("build_number", json!("43")),
        ("channel", json!("beta")),
    ] {
        let observed = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let root = observed.path();
        let mut authority = checked_release_authority_with_observations(
            root,
            now,
            now,
            None,
            None,
            |record| record[axis] = replacement.clone(),
            |_| {},
        )?;
        let observed_expectation = authority
            .configuration
            .release_expectation()
            .ok_or("observed fixture expectation")?;
        let mut observed_tuple =
            serde_json::to_value(ReleaseRecordDto::from(&observed_expectation.record))?;
        observed_tuple
            .as_object_mut()
            .ok_or("release record")?
            .remove("record_digest");
        let mut expected_observation = approved_tuple.clone();
        expected_observation[axis] = replacement;
        assert_eq!(observed_tuple, expected_observation, "only {axis} changes");

        // Qualify the alternate evidence before restoring the fixed operator
        // expectation. The release and runtime signatures are checked for the
        // exact alternate record and manifest, with the same policy and clock.
        let verified = execute_with_authority(release_invocation("pass")?, root, now, &authority)?;
        assert_eq!(verified.exit_code, 0, "{axis}: {}", verified.payload.json);
        authority.configuration = approved_authority.configuration.clone();
        let error = match execute_with_authority(release_invocation("pass")?, root, now, &authority)
        {
            Err(error) => error,
            Ok(result) => {
                return Err(format!(
                    "foreign {axis} bypassed operator authority: {}",
                    result.payload.json
                )
                .into());
            }
        };
        assert!(
            matches!(
                error.downcast_ref::<ProtectedPreparationError>(),
                Some(ProtectedPreparationError::Authority(
                    AuthorityError::Invalid
                ))
            ),
            "{axis}: {error}"
        );
    }
    Ok(())
}

#[test]
fn verified_release_requires_the_independently_pinned_manifest() -> Result<(), Box<dyn Error>> {
    let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
    let root = repository.path();
    let now = "2026-08-08T12:00:00Z".parse()?;
    let wrong_manifest = SubjectManifestDigest::hash_content(b"different approved manifest");
    let authority = checked_release_authority_with_observations(
        root,
        now,
        now,
        None,
        Some(wrong_manifest),
        |_| {},
        |_| {},
    )?;
    let fixture = authority
        .snapshot
        .as_ref()
        .ok_or("verified fixture snapshot")?;
    assert_ne!(fixture.manifest_digest(), wrong_manifest);
    assert!(!fixture.receipts.is_empty());
    let result = execute_with_authority(release_invocation("pass")?, root, now, &authority)?;
    assert_eq!(result.exit_code, 7, "{}", result.payload.json);
    assert_eq!(result.payload.json["result"]["status"], "unknown");
    Ok(())
}

#[test]
fn signed_current_release_and_runtime_cannot_rescue_stale_evidence() -> Result<(), Box<dyn Error>> {
    let now: UtcInstant = "2026-08-08T12:00:00Z".parse()?;
    let stale_at = "2026-08-08T11:59:58Z".parse()?;
    for (observed_at, expected_exit, expected_status) in
        [(now, 0, "pass"), (stale_at, 7, "unknown")]
    {
        let repository = release_fixture_with("pass", false, "signed_ci", |root| {
            each_target_only(root)?;
            rewrite_contract(
                root,
                "eqm/policies/release.toml",
                "maximum_age = 86400000",
                "maximum_age = 1000",
            )
        })?;
        let root = repository.path();
        let authority = checked_release_authority_with_observations(
            root,
            now,
            observed_at,
            None,
            None,
            |_| {},
            |_| {},
        )?;
        let result = execute_with_authority(release_invocation("pass")?, root, now, &authority)?;
        let reported: &Value = &result.payload.json["result"];
        assert_eq!(result.exit_code, expected_exit, "{observed_at}: {reported}");
        assert_eq!(reported["status"], expected_status);
        assert_eq!(reported["exposure"], json!(["runtime_facts:match"]));
    }
    Ok(())
}
