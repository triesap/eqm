//! Complete stable matrix query views.

use super::{CommandExecution, evaluation, release_check};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{SessionRequest, prepare};
use eqm_application::evaluation::evaluate_stored_development;
use eqm_application::prepare_development_scope;
use eqm_application::query::{
    DevelopmentMatrixView, parse_matrix_kind, prepare_development_matrix,
    project_development_matrix, uses_development_evidence,
};
use eqm_domain::{Diagnostic, DiagnosticCode, Severity, UtcInstant};
use eqm_protocol::{CommandIdentity, EvaluationModeDto, InvocationContextDto, ReportEnvelope};
use std::error::Error;
use std::path::Path;

/// Generates one complete non-executing matrix view.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    execute_at(parsed, start, None)
}

pub(super) fn execute_at(
    parsed: ParsedCli,
    start: &Path,
    instant: Option<UtcInstant>,
) -> Result<CommandExecution, Box<dyn Error>> {
    execute_with_authority(parsed, start, instant, &release_check::UnconfiguredTrust)
}

pub(super) fn execute_with_authority(
    parsed: ParsedCli,
    start: &Path,
    instant: Option<UtcInstant>,
    authority: &impl release_check::ReleaseTrustAuthority,
) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let legacy_mcp_report = parsed.global.legacy_mcp_report;
    let profiles = parsed.global.profiles.clone();
    let scenarios = parsed.global.scenarios.clone();
    let policy = parsed.global.policy.clone();
    let kind_name = parsed.command.operands[0].clone();
    let unit_filter = option_value(&parsed, "--unit").map(ToOwned::to_owned);
    let target_filter = option_value(&parsed, "--target").map(ToOwned::to_owned);
    let release_path = option_value(&parsed, "--release-record").map(ToOwned::to_owned);
    let request =
        SessionRequest::new(parsed.global, parsed.command.name).with_evaluation_time(instant);
    let session = prepare(&request, start)?;
    let assessed = release_path
        .as_deref()
        .map(|path| {
            let claims =
                evaluation::release_selection_request(policy.as_deref(), &profiles, &scenarios)?;
            release_check::assess_release(&session, &claims, path, authority)
        })
        .transpose()?;
    let kind = parse_matrix_kind(&kind_name)?;
    evaluation::validate_scope_filters(
        session.finalized().graph(),
        unit_filter.as_deref(),
        target_filter.as_deref(),
    )?;
    let unit = unit_filter.as_deref().map(str::parse).transpose()?;
    let target = target_filter.as_deref().map(str::parse).transpose()?;
    let protected = assessed
        .as_ref()
        .and_then(release_check::ReleaseAssessment::protected_projection);
    let development = if protected.is_none() {
        let selection =
            evaluation::selection_request_with_scopes(policy.as_deref(), &profiles, &scenarios)?;
        Some(prepare_development_scope(session.finalized(), &selection)?)
    } else {
        None
    };
    let (universe, identities) = protected
        .or_else(|| {
            development
                .as_ref()
                .map(|(scope, identities)| (scope.universe(), identities))
        })
        .ok_or("matrix scope unavailable")?;
    let stored = if uses_development_evidence(kind) {
        let (scope, _) = development
            .as_ref()
            .ok_or("development matrix scope unavailable")?;
        Some(evaluate_stored_development(&session, scope)?)
    } else {
        None
    };
    let matrix = if assessed.is_some() {
        release_check::project_release_assessment(
            kind,
            universe,
            assessed.as_ref(),
            unit.as_ref(),
            target.as_ref(),
        )?
    } else {
        prepare_development_matrix(
            kind,
            universe,
            stored.as_ref(),
            unit.as_ref(),
            target.as_ref(),
        )?
    };
    let mut diagnostics = match (&assessed, &development) {
        (Some(assessment), _)
            if protected.is_none()
                && !matrix
                    .cells
                    .iter()
                    .any(|cell| assessment.describes_column(&cell.column)) =>
        {
            vec![Diagnostic::new(
                DiagnosticCode::from_number(502).ok_or("diagnostic code")?,
                Severity::Warning,
                assessment.unavailable_reason(),
                None,
                Vec::new(),
                Some("Supply the exact subject and current independent assessment inputs.".into()),
            )?]
        }
        (None, Some((scope, _))) => evaluation::scope_diagnostics(scope.derivation())?,
        _ => Vec::new(),
    };
    if let Some(assessment) = &assessed {
        diagnostics.extend(assessment.matrix_exposure_diagnostics(&matrix)?);
    }
    let DevelopmentMatrixView {
        result,
        diagnostics,
    } = project_development_matrix(
        matrix,
        kind,
        identities,
        stored.as_ref(),
        diagnostics,
        |column| {
            assessed
                .as_ref()
                .filter(|assessment| assessment.describes_column(column))
                .map(release_check::ReleaseAssessment::unavailable_reason)
        },
    )?;
    let cell_count = result.cells.len();
    let envelope = ReportEnvelope::new(
        CommandIdentity::Matrix,
        Some(session.workspace_digest()),
        context(offline, session.evaluation_time(), release_path.is_some())?,
        Some(result),
        diagnostics
            .iter()
            .map(eqm_protocol::DiagnosticDto::from_domain)
            .collect(),
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human: format!("{kind_name} matrix: {cell_count} cells"),
            json: serde_json::from_slice(&crate::renderer::result_bytes(
                &envelope,
                legacy_mcp_report,
                eqm_protocol::MAX_REPORT_JSON_BYTES,
            )?)?,
            sarif: None,
            markdown: None,
        },
        exit_code: 0,
    })
}

fn option_value<'a>(parsed: &'a ParsedCli, name: &str) -> Option<&'a str> {
    parsed.command.options.get(name)?.first()?.as_deref()
}

fn context(
    offline: bool,
    at: UtcInstant,
    exact_release: bool,
) -> Result<InvocationContextDto<(), ()>, Box<dyn Error>> {
    Ok(InvocationContextDto::new(
        if exact_release {
            EvaluationModeDto::Release
        } else {
            EvaluationModeDto::Development
        },
        Vec::new(),
        None,
        None,
        offline,
        at,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ParseOutcome, parse};
    use eqm_application::query::generate_comparison_matrix;
    use eqm_engine::MatrixStatus;
    use std::fs;

    #[test]
    fn matrix_context_preserves_injected_subsecond_instant() -> Result<(), Box<dyn Error>> {
        let at: UtcInstant = "2026-01-02T03:04:05.000000123Z".parse()?;
        let value = serde_json::to_value(context(false, at, false)?)?;
        assert_eq!(value["evaluated_at"], "2026-01-02T03:04:05.000000123Z");
        Ok(())
    }

    #[test]
    fn all_matrix_views_are_complete_and_filters_are_exact() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        for kind in [
            "conformance",
            "evidence",
            "exposure",
            "release",
            "equivalence",
        ] {
            let ParseOutcome::Run(parsed) = parse([
                "matrix",
                kind,
                "--unit",
                "account.create.signup.identifier",
                "--target",
                "android",
                "--format",
                "json",
                "--no-progress",
            ])?
            else {
                return Err("unexpected help".into());
            };
            let result = execute(parsed, root)?;
            assert_eq!(result.exit_code, 0, "{kind}");
            assert_eq!(result.payload.json["result"]["matrix_kind"], kind);
            assert!(
                !result.payload.json["result"]["cells"]
                    .as_array()
                    .ok_or("cells")?
                    .is_empty()
            );
        }
        Ok(())
    }

    #[test]
    fn unresolved_scope_uses_exact_target_membership_and_retains_evidence_axes()
    -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let policy = root.join("eqm/policies/consumer.critical_flow.toml");
        let current = fs::read_to_string(&policy)?;
        fs::write(
            &policy,
            format!(
                "{current}\n[[rules]]\nminimum_level = \"required\"\nfacets = [\"structure\"]\nminimum_trust = \"trusted_ci\"\nmaximum_age = 86400000\nminimum_count = 1\n[rules.selector]\nunits = [\"account.create.signup.otp\"]\n"
            ),
        )?;
        let contracts = root.join("eqm/contracts");
        let original = contracts.join("participation.signup.identifier.toml");
        let authored = fs::read_to_string(&original)?;
        let invoke = |kind: &str, filter: &[&str]| -> Result<serde_json::Value, Box<dyn Error>> {
            let ParseOutcome::Run(parsed) = parse(
                ["matrix", kind, "--format", "json"]
                    .into_iter()
                    .chain(filter.iter().copied()),
            )?
            else {
                return Err("matrix fixture request".into());
            };
            Ok(execute(parsed, root)?.payload.json)
        };
        let unit = "account.create.signup.identifier";
        fs::remove_file(&original)?;
        let only_unresolved = invoke("evidence", &["--unit", unit])?;
        let result = &only_unresolved["result"];
        assert_eq!(
            result["columns"],
            serde_json::json!([{"id":"facet:behavior", "label":"behavior"}])
        );
        assert_eq!(result["cells"][0]["status"], "unknown");
        assert_eq!(result["cells"][0]["obligations"], serde_json::json!([]));
        assert_eq!(
            result["cells"][0]["diagnostic_codes"],
            serde_json::json!(["EQM-E0501"])
        );
        let complete = invoke("evidence", &[])?;
        assert!(
            complete["result"]["columns"]
                .as_array()
                .ok_or("complete facets")?
                .iter()
                .any(|column| column["id"] == "facet:structure")
        );

        fs::write(
            &original,
            authored.replace("targets = [\"android\", \"ios\"]", "targets = [\"ios\"]"),
        )?;
        let conformance = invoke("conformance", &[])?;
        let cells = conformance["result"]["cells"]
            .as_array()
            .ok_or("conformance cells")?;
        let status = |row: &str, column: &str| {
            cells
                .iter()
                .find(|cell| cell["row"] == row && cell["column"] == column)
                .map(|cell| &cell["status"])
        };
        assert_eq!(
            status("unit:account.create.signup.identifier", "target:android"),
            Some(&serde_json::json!("unknown"))
        );
        assert_eq!(
            status("unit:account.create.signup.identifier", "target:ios"),
            Some(&serde_json::json!("missing"))
        );
        for target in ["target:android", "target:ios"] {
            assert_eq!(
                status("unit:account.create.signup.otp", target),
                Some(&serde_json::json!("unknown"))
            );
        }
        assert!(
            conformance["diagnostics"]
                .as_array()
                .ok_or("scope diagnostics")?
                .iter()
                .any(|diagnostic| {
                    diagnostic["code"] == "EQM-E0500"
                        && diagnostic["message"].as_str().is_some_and(|message| {
                            message.contains("required evidence is missing for `eqm:v2:obligation:")
                        })
                })
        );
        let scenario = "account.create.signup.otp";
        let complete = invoke("equivalence", &["--unit", scenario])?;
        let filtered = invoke("equivalence", &["--unit", scenario, "--target", "ios"])?;
        assert_eq!(complete["result"], filtered["result"]);
        assert_eq!(complete["result"]["cells"][0]["status"], "unknown");
        assert!(
            complete["result"]["cells"][0]["diagnostic_codes"]
                .as_array()
                .ok_or("comparison codes")?
                .iter()
                .any(|code| code == "EQM-E0501")
        );
        Ok(())
    }

    #[test]
    fn matrices_display_explicit_provider_nonparticipation_for_its_depender()
    -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let config = root.join("eqm.toml");
        fs::write(
            &config,
            fs::read_to_string(&config)?.replace(
                "[targets.ios]",
                "[targets.ios]\nproviders = [\"provider.identity\"]",
            ),
        )?;
        let contracts = root.join("eqm/contracts");
        fs::write(
            contracts.join("provider.identity.toml"),
            format!(
                "schema = \"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/provider.schema.json\"\nid = \"provider.identity\"\nconfiguration_digest = \"{}\"\nowners = [\"owner://team/providers\"]\n",
                eqm_domain::Sha256Digest::hash_content(b"matrix provider configuration")
            ),
        )?;
        let surface = contracts.join("auth.signup.identifier.toml");
        fs::write(
            &surface,
            fs::read_to_string(&surface)?.replace(
                "scope = \"each_target\"",
                "scope = \"shared_provider\"\nprovider = \"provider.identity\"",
            ),
        )?;
        let participation = contracts.join("participation.signup.identifier.toml");
        fs::write(
            &participation,
            fs::read_to_string(&participation)?.replace("always = true", "always = false"),
        )?;
        for kind in ["conformance", "evidence"] {
            let ParseOutcome::Run(parsed) = parse([
                "matrix",
                kind,
                "--unit",
                "account.create.signup.identifier",
                "--target",
                "ios",
                "--format",
                "json",
            ])?
            else {
                return Err("matrix fixture request".into());
            };
            let matrix = execute(parsed, root)?.payload.json;
            let Some([cell]) = matrix["result"]["cells"].as_array().map(Vec::as_slice) else {
                return Err("one explicit provider cell".into());
            };
            assert_eq!(cell["status"], "not_applicable");
            assert_eq!(cell["obligations"], serde_json::json!([]));
        }
        Ok(())
    }

    #[test]
    fn separate_target_conformance_cannot_establish_checked_comparison()
    -> Result<(), Box<dyn Error>> {
        use eqm_engine::{
            CoverageStatus, EvidenceOutcome, FacetEvaluationInput, FreshnessStatus,
            SupportingCheck, TrustEvaluation, TruthValue, WaiverEvaluation,
        };

        let repository = crate::test_support::example_repository()?;
        let request = SessionRequest::new(Default::default(), crate::cli::CommandName::Matrix);
        let session = prepare(&request, repository.path())?;
        let (prepared, _) = prepare_development_scope(
            session.finalized(),
            &evaluation::selection_request(None, &[])?,
        )?;
        let unit = "account.create.signup.identifier".parse()?;
        let ios = "ios".parse()?;
        for ios_outcome in [EvidenceOutcome::Satisfied, EvidenceOutcome::Failed] {
            let inputs = prepared
                .universe()
                .coordinates()
                .iter()
                .map(|key| {
                    let outcome = if key.subject.participates(&ios) {
                        ios_outcome
                    } else {
                        EvidenceOutcome::Satisfied
                    };
                    (
                        key.clone(),
                        FacetEvaluationInput {
                            applicability: TruthValue::True,
                            context_valid: true,
                            coverage: CoverageStatus::Covered,
                            outcome,
                            freshness: FreshnessStatus::Fresh,
                            trust: TrustEvaluation::Sufficient,
                            structure: SupportingCheck::NotRequired,
                            exposure: SupportingCheck::NotRequired,
                            release: SupportingCheck::NotRequired,
                            waiver: WaiverEvaluation::NotApplied(Default::default()),
                        },
                    )
                })
                .collect();
            let checked =
                eqm_application::evaluate_prepared_participant_conformance(&prepared, inputs)?;
            let full = generate_comparison_matrix(checked.resolution(), None, Some(&unit), None)?;
            let filtered =
                generate_comparison_matrix(checked.resolution(), None, Some(&unit), Some(&ios))?;
            let [cell] = full.cells.as_slice() else {
                return Err("one comparison cell".into());
            };
            assert_eq!(cell.value.status, MatrixStatus::Unknown);
            assert_eq!(full, filtered);
        }
        Ok(())
    }
}
