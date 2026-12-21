//! Thin CLI adapter over application-owned policy selection preparation.

use crate::session::PreparedSession;
use eqm_application::{
    PolicyReference, PolicySelectionRequest, PreparedObligationIdentities, PreparedObligations,
    ProfileSelection, prepare_development_scope,
};
use eqm_domain::{
    DimensionId, FullRequirementId, PolicyId, ProfileId, RequirementScenarioBindings, Revision,
    ScenarioId, ScenarioRef, SymbolicValueId,
};
use eqm_engine::AuthorityOrigin;
use std::error::Error;

pub use eqm_application::query::{
    evaluated_obligation_dto, scope_diagnostics, validate_scope_filters,
};

/// Parses CLI policy/profile arguments into the shared typed selection request.
pub fn selection_request(
    policy: Option<&str>,
    requested: &[String],
) -> Result<PolicySelectionRequest, Box<dyn Error>> {
    selection_request_for_origin(AuthorityOrigin::CandidateLocal, policy, requested)
}

/// Parses repeatable exact scope claims without semantic graph lookup.
pub fn selection_request_with_scopes(
    policy: Option<&str>,
    requested: &[String],
    scenarios: &[String],
) -> Result<PolicySelectionRequest, Box<dyn Error>> {
    with_scope_arguments(selection_request(policy, requested)?, scenarios)
}

/// Parses release claims for the independent protected authority operation.
pub(super) fn release_selection_request(
    policy: Option<&str>,
    requested: &[String],
    scenarios: &[String],
) -> Result<PolicySelectionRequest, Box<dyn Error>> {
    with_scope_arguments(
        selection_request_for_origin(AuthorityOrigin::ProtectedBaseline, policy, requested)?,
        scenarios,
    )
}

fn selection_request_for_origin(
    origin: AuthorityOrigin,
    policy: Option<&str>,
    requested: &[String],
) -> Result<PolicySelectionRequest, Box<dyn Error>> {
    let policy = policy.map(parse_policy).transpose()?;
    let profiles = requested
        .iter()
        .map(|value| parse_profile(value))
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    Ok(PolicySelectionRequest::new(origin, policy, profiles))
}

fn with_scope_arguments(
    input: PolicySelectionRequest,
    scenarios: &[String],
) -> Result<PolicySelectionRequest, Box<dyn Error>> {
    if scenarios.is_empty() {
        return Ok(input);
    }
    let entries = scenarios
        .iter()
        .map(|value| {
            let (requirement, reference) = value
                .split_once('=')
                .ok_or("scenario selection requires FULL_REQUIREMENT=SCENARIO_ID@REVISION")?;
            let (id, revision) = reference
                .split_once('@')
                .ok_or("scenario selection requires an exact revision")?;
            Ok((
                FullRequirementId::new(requirement)?,
                ScenarioRef::new(ScenarioId::new(id)?, parse_revision(revision)?),
            ))
        })
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    Ok(input.with_scope_bindings(RequirementScenarioBindings::new(entries)?))
}

/// Parses CLI selectors and returns the application-owned scope and identities.
pub(super) fn prepare_scope<'a>(
    session: &'a PreparedSession,
    policy: Option<&str>,
    requested: &[String],
    scenarios: &[String],
) -> Result<(PreparedObligations<'a>, PreparedObligationIdentities), Box<dyn Error>> {
    let input = selection_request_with_scopes(policy, requested, scenarios)?;
    Ok(prepare_development_scope(session.finalized(), &input)?)
}

fn parse_policy(value: &str) -> Result<PolicyReference, Box<dyn Error>> {
    let (id, revision) = match value.split_once('@') {
        Some((id, revision)) => (id, Some(parse_revision(revision)?)),
        None => (value, None),
    };
    Ok(PolicyReference::new(PolicyId::new(id)?, revision))
}

fn parse_profile(value: &str) -> Result<ProfileSelection, Box<dyn Error>> {
    let (head, assignments) = value.split_once('=').unwrap_or((value, ""));
    let (id, revision) = match head.split_once('@') {
        Some((id, revision)) => (id, Some(parse_revision(revision)?)),
        None => (head, None),
    };
    let values = if assignments.is_empty() {
        Vec::new()
    } else {
        assignments
            .split(',')
            .map(|assignment| {
                let (dimension, value) = assignment.split_once(':').ok_or("profile assignment")?;
                Ok((
                    DimensionId::new(dimension)?,
                    Some(SymbolicValueId::new(value)?),
                ))
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?
    };
    Ok(ProfileSelection::new(ProfileId::new(id)?, revision, values))
}

fn parse_revision(value: &str) -> Result<Revision, Box<dyn Error>> {
    let revision = value
        .parse::<u64>()
        .map_err(|_| "revision must be a positive integer")?;
    Ok(Revision::new(revision)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ColorWhen, CommandName, GlobalOptions, OutputFormat};
    use crate::session::{SessionRequest, prepare};
    use eqm_domain::UtcInstant;
    use eqm_engine::ScopeSubject;
    use std::collections::BTreeSet;
    use std::error::Error;

    fn global() -> GlobalOptions {
        GlobalOptions {
            config: None,
            profiles: Vec::new(),
            scenarios: Vec::new().into_boxed_slice(),
            policy: None,
            format: OutputFormat::Json,
            offline: true,
            no_progress: true,
            color: ColorWhen::Never,
            baseline: None,
            output: None,
            legacy_mcp_report: false,
        }
    }

    fn query(
        root: &std::path::Path,
        arguments: &[&str],
    ) -> Result<serde_json::Value, Box<dyn Error>> {
        let crate::cli::ParseOutcome::Run(parsed) = crate::cli::parse(arguments.iter().copied())?
        else {
            return Err("query did not parse as a command".into());
        };
        Ok(crate::commands::execute(parsed, root)?.payload.json)
    }

    fn references(
        value: &serde_json::Value,
        field: &str,
    ) -> Result<BTreeSet<String>, Box<dyn Error>> {
        let values = value.as_array().ok_or("expected reference array")?;
        values
            .iter()
            .map(|value| {
                let value = if field.is_empty() {
                    value
                } else {
                    &value[field]
                };
                Ok(value
                    .as_str()
                    .ok_or("expected reference string")?
                    .to_owned())
            })
            .collect()
    }

    fn query_references(value: &serde_json::Value) -> Result<BTreeSet<String>, Box<dyn Error>> {
        let report = eqm_protocol::ObligationsReportV2Dto::from_json(&serde_json::to_vec(value)?)?;
        let eqm_protocol::ObligationsReportV2Dto::Success { result, .. } = report else {
            return Err("expected successful scope query".into());
        };
        Ok(result
            .records
            .iter()
            .filter_map(|record| match record {
                eqm_protocol::ObligationViewV2Dto::Required { reference, .. } => {
                    Some(reference.clone())
                }
                eqm_protocol::ObligationViewV2Dto::Unresolved { .. } => None,
            })
            .collect())
    }

    #[test]
    fn actual_queries_share_complete_references_before_presentation_filters()
    -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let instant: UtcInstant = "2026-01-02T03:04:05Z".parse()?;
        let session = prepare(
            &SessionRequest::at(global(), CommandName::Obligations, instant),
            repository.path(),
        )?;
        let (scope, identities) = prepare_scope(&session, None, &[], &[])?;
        let prepared = scope.derivation();
        let all = query(repository.path(), &["obligations"])?;
        let all_refs = query_references(&all)?;
        assert_eq!(
            all["result"]["denominator"]["required"],
            prepared.obligations.len()
        );
        assert_eq!(
            all["result"]["denominator"]["unresolved"],
            prepared.unresolved.len()
        );
        assert!(!all_refs.is_empty());
        let prepared_refs = identities
            .identities()
            .values()
            .map(|identity| identity.reference())
            .collect::<BTreeSet<_>>();
        assert_eq!(all_refs, prepared_refs);
        assert!(
            all_refs
                .iter()
                .all(|value| value.starts_with("eqm:v2:obligation:sha256:"))
        );

        let first = prepared
            .obligations
            .values()
            .next()
            .ok_or("positive coordinate absent")?;
        let unit = first.key.unit.as_str();
        let ScopeSubject::Target(target) = &first.key.subject else {
            return Err("example must have a target coordinate".into());
        };
        let subset = prepared
            .obligations
            .values()
            .filter(|value| {
                value.key.unit.as_str() == unit && value.key.subject == first.key.subject
            })
            .map(|value| {
                Ok(identities
                    .identities()
                    .get(&value.key)
                    .ok_or("filtered obligation identity")?
                    .reference())
            })
            .collect::<Result<BTreeSet<_>, Box<dyn Error>>>()?;
        assert!(!subset.is_empty());
        assert!(subset.len() < all_refs.len());
        let filtered = query(
            repository.path(),
            &["obligations", "--unit", unit, "--target", target.as_str()],
        )?;
        assert_eq!(query_references(&filtered)?, subset);
        assert_eq!(
            filtered["result"]["denominator"],
            all["result"]["denominator"]
        );
        let context = query(
            repository.path(),
            &[
                "context",
                unit,
                "--target",
                target.as_str(),
                "--max-bytes",
                "1000000",
            ],
        )?;
        assert_eq!(references(&context["result"]["obligations"], "id")?, subset);

        let check = query(repository.path(), &["check"])?;
        let finding_refs = check["result"]["findings"]
            .as_array()
            .ok_or("findings")?
            .iter()
            .filter(|value| value["diagnostic_code"] == "EQM-E0500")
            .map(|value| {
                Ok(value["obligation"]
                    .as_str()
                    .ok_or("finding reference")?
                    .to_owned())
            })
            .collect::<Result<BTreeSet<_>, Box<dyn Error>>>()?;
        assert_eq!(finding_refs, all_refs);
        for args in [
            vec!["matrix", "conformance"],
            vec![
                "matrix",
                "conformance",
                "--unit",
                unit,
                "--target",
                target.as_str(),
            ],
        ] {
            let matrix = query(repository.path(), &args)?;
            let refs = matrix["result"]["cells"]
                .as_array()
                .ok_or("matrix cells")?
                .iter()
                .map(|cell| references(&cell["obligations"], ""))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .flatten()
                .collect::<BTreeSet<_>>();
            assert_eq!(
                refs,
                if args.len() == 2 {
                    all_refs.clone()
                } else {
                    subset.clone()
                }
            );
        }

        let binding = session
            .finalized()
            .graph()
            .bindings()
            .values()
            .find(|binding| binding.unit().as_str() == unit && binding.target() == target)
            .ok_or("example binding")?;
        let artifact = binding
            .artifacts()
            .values()
            .values()
            .next()
            .ok_or("example artifact")?;
        let baseline = session.workspace_digest().to_string();
        let affected = query(
            repository.path(),
            &[
                "--baseline",
                &baseline,
                "affected",
                "--path",
                artifact.path().as_str(),
            ],
        )?;
        let affected_refs = references(&affected["result"]["obligations"], "")?;
        assert!(!affected_refs.is_empty());
        assert!(affected_refs.is_subset(&all_refs));
        let original_reference = identities
            .identities()
            .get(&first.key)
            .ok_or("original obligation identity")?
            .reference();
        assert!(affected_refs.contains(&original_reference));

        // Hiding pending rows keeps the prepared universe intact.
        let hidden = query(repository.path(), &["obligations", "--status", "unknown"])?;
        assert!(query_references(&hidden)?.is_empty());
        assert_eq!(
            hidden["result"]["denominator"],
            all["result"]["denominator"]
        );
        let unsupported = query(repository.path(), &["obligations", "--status", "satisfied"])?;
        assert_eq!(unsupported["outcome"], "error");
        assert_eq!(unsupported["error"]["code"], "invalid_request");
        assert!(unsupported.get("result").is_none());
        assert_eq!(prepared.obligations.len(), all_refs.len());
        let policy = repository
            .path()
            .join("eqm/policies/consumer.critical_flow.toml");
        let original = std::fs::read_to_string(&policy)?;
        let changed = original.replace("minimum_count = 1", "minimum_count = 2");
        assert_ne!(original, changed);
        std::fs::write(policy, changed)?;
        let revised_session = prepare(
            &SessionRequest::at(global(), CommandName::Obligations, instant),
            repository.path(),
        )?;
        let (_, revised_identities) = prepare_scope(&revised_session, None, &[], &[])?;
        let revised_reference = revised_identities
            .identities()
            .get(&first.key)
            .ok_or("revised obligation identity")?
            .reference();
        assert_ne!(revised_reference, original_reference);
        Ok(())
    }

    #[test]
    fn duplicate_profile_selection_rejects_at_the_transport_adapter() -> Result<(), Box<dyn Error>>
    {
        let repository = crate::test_support::example_repository()?;
        let instant: UtcInstant = "2026-01-02T03:04:05Z".parse()?;
        let session = prepare(
            &SessionRequest::at(global(), CommandName::Context, instant),
            repository.path(),
        )?;
        let error = prepare_scope(
            &session,
            None,
            &[
                "audience.default=region:eu".to_owned(),
                "audience.default=region:us".to_owned(),
            ],
            &[],
        )
        .err()
        .ok_or("duplicate profile selection was admitted")?;
        assert!(error.to_string().contains("more than once"), "{error}");

        // A distinct complete selection still resolves and derives obligations.
        let (prepared, _) = prepare_scope(
            &session,
            None,
            &["audience.default=region:eu".to_owned()],
            &[],
        )?;
        assert!(!prepared.derivation().obligations.is_empty());
        Ok(())
    }

    #[test]
    fn duplicate_profile_dimensions_reject_before_selection() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let instant: UtcInstant = "2026-01-02T03:04:05Z".parse()?;
        let session = prepare(
            &SessionRequest::at(global(), CommandName::Context, instant),
            repository.path(),
        )?;
        let error = prepare_scope(
            &session,
            None,
            &["audience.default=region:eu,region:us".to_owned()],
            &[],
        )
        .err()
        .ok_or("duplicate profile dimension was admitted")?;
        assert!(error.to_string().contains("DuplicateDimension"), "{error}");
        Ok(())
    }

    #[test]
    fn explicit_policy_and_profile_revisions_resolve_exactly() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let instant: UtcInstant = "2026-01-02T03:04:05Z".parse()?;
        let session = prepare(
            &SessionRequest::at(global(), CommandName::Context, instant),
            repository.path(),
        )?;
        // The exact revision resolves through the explicit reference.
        let (prepared, _) = prepare_scope(
            &session,
            Some("consumer.critical_flow@1"),
            &["audience.default@1=region:eu".to_owned()],
            &[],
        )?;
        assert!(!prepared.derivation().obligations.is_empty());

        // A missing exact revision is not silently replaced by a latest one.
        let policy_error = prepare_scope(&session, Some("consumer.critical_flow@2"), &[], &[])
            .err()
            .ok_or("missing policy revision was admitted")?;
        assert!(
            policy_error.to_string().contains("not found"),
            "{policy_error}"
        );
        let profile_error = prepare_scope(
            &session,
            None,
            &["audience.default@9=region:eu".to_owned()],
            &[],
        )
        .err()
        .ok_or("missing profile revision was admitted")?;
        assert!(
            profile_error.to_string().contains("not found"),
            "{profile_error}"
        );
        Ok(())
    }
    #[test]
    fn scenario_transport_and_graph_validation_are_exact() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        std::fs::write(
            repository.path().join("eqm/contracts/scenario.cli.toml"),
            "schema = \"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/scenario.schema.json\"\nid = \"scenario.cli\"\nrevision = 1\n[[participants]]\nid = \"actor\"\nrole = \"edge\"\n[participants.subject]\ntarget = \"android\"\n[[participants]]\nid = \"observer\"\nrole = \"observer\"\n[participants.subject]\ntarget = \"android\"\n[[dependencies]]\nfrom = \"observer\"\nto = \"actor\"\n",
        )?;
        let session = prepare(
            &SessionRequest::at(
                global(),
                CommandName::Context,
                "2026-01-02T03:04:05Z".parse()?,
            ),
            repository.path(),
        )?;
        let valid = "account.create.signup.otp#valid_code_advances=scenario.cli@1".to_owned();
        let (positive, _) = prepare_scope(&session, None, &[], std::slice::from_ref(&valid))?;
        assert!(positive.derivation().obligations.keys().any(|key| matches!(&key.subject,
            ScopeSubject::Scenario(scope) if scope.participants().len() == 2 && scope.dependencies().len() == 1)));
        for invalid in [
            "account.create.signup.otp#valid_code_advances=scenario.cli",
            "account.create.signup.otp#valid_code_advances=scenario.cli@0",
            "account.create.signup.otp#valid_code_advances=scenario.cli@2",
            "account.create.signup.otp#valid_code_advances=scenario.missing@1",
            "account.create.signup.otp#missing=scenario.cli@1",
            "account.create.signup.identifier#email_default=scenario.cli@1",
        ] {
            assert!(
                prepare_scope(&session, None, &[], &[invalid.to_owned()]).is_err(),
                "{invalid}"
            );
        }
        for second in [
            valid.clone(),
            "account.create.signup.otp#valid_code_advances=scenario.cli@2".to_owned(),
        ] {
            assert!(selection_request_with_scopes(None, &[], &[valid.clone(), second]).is_err());
        }
        let (omitted, _) = prepare_scope(&session, None, &[], &[])?;
        assert!(
            omitted
                .derivation()
                .unresolved
                .iter()
                .any(|coordinate| coordinate.reason
                    == eqm_engine::UnresolvedReason::MissingScopeAuthority)
        );
        Ok(())
    }
}
