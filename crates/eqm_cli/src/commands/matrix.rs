//! Complete stable matrix query views.

use super::{CommandExecution, evaluation, release_check};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{SessionRequest, prepare};
use eqm_application::evaluation::evaluate_stored_development;
use eqm_application::prepare_development_scope;
use eqm_application::query::generate_comparison_matrix;
use eqm_domain::UtcInstant;
use eqm_engine::{FacetStatus, MatrixAxisKey, MatrixKind, MatrixStatus, generate_evaluated_matrix};
use eqm_protocol::{
    CommandIdentity, EvaluationModeDto, FacetStatusDto, InvocationContextDto, MatrixAxisDto,
    MatrixCellDto, MatrixResultDto, ReportEnvelope,
};
use std::collections::BTreeSet;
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
    let selection =
        evaluation::selection_request_with_scopes(policy.as_deref(), &profiles, &scenarios)?;
    let (prepared, identities) = prepare_development_scope(session.finalized(), &selection)?;
    let derived = prepared.derivation();
    let kind = parse_kind(&kind_name)?;
    evaluation::validate_scope_filters(
        session.finalized().graph(),
        unit_filter.as_deref(),
        target_filter.as_deref(),
    )?;
    let unit = unit_filter.as_deref().map(str::parse).transpose()?;
    let target = target_filter.as_deref().map(str::parse).transpose()?;
    let evaluated = matches!(
        kind,
        MatrixKind::Conformance | MatrixKind::Evidence | MatrixKind::Equivalence
    );
    let stored = evaluated
        .then(|| evaluate_stored_development(&session, &prepared))
        .transpose()?;
    let assessed = release_path
        .as_deref()
        .map(|path| release_check::assess_release_for_matrix(&session, &selection, path))
        .transpose()?;
    let mut matrix = if let Some(stored) = &stored {
        let resolution = stored.conformance().resolution();
        if kind == MatrixKind::Equivalence {
            generate_comparison_matrix(resolution, None, unit.as_ref(), target.as_ref())?
        } else {
            generate_evaluated_matrix(kind, resolution, unit.as_ref(), target.as_ref())?
        }
    } else {
        release_check::project_release_assessment(
            kind,
            prepared.universe(),
            assessed.as_ref(),
            unit.as_ref(),
            target.as_ref(),
        )?
    };
    let mut diagnostics = if assessed.is_some() {
        Vec::new()
    } else {
        evaluation::scope_diagnostics(derived)?
    };
    if matches!(
        kind,
        MatrixKind::Exposure | MatrixKind::Release | MatrixKind::Equivalence
    ) {
        let code = eqm_domain::DiagnosticCode::from_number(502).ok_or("diagnostic code")?;
        let mut reasons = BTreeSet::new();
        for cell in &mut matrix.cells {
            if cell.value.status != MatrixStatus::Unknown {
                continue;
            }
            let reason = if kind == MatrixKind::Equivalence {
                "An independently checked comparison for the complete target cohort is unavailable."
            } else if let Some(assessment) = assessed
                .as_ref()
                .filter(|assessment| assessment.describes_column(&cell.column))
            {
                assessment.unavailable_reason()
            } else {
                "An exact release record was not selected for this target."
            };
            cell.value.diagnostics.insert(code);
            reasons.insert(reason);
        }
        for reason in reasons {
            diagnostics.push(eqm_domain::Diagnostic::new(
                code,
                eqm_domain::Severity::Warning,
                reason,
                None,
                Vec::new(),
                Some("Supply the exact subject and current independent assessment inputs.".into()),
            )?);
        }
    }
    if let Some(stored) = &stored {
        let coordinates: BTreeSet<_> = matrix
            .cells
            .iter()
            .flat_map(|cell| cell.value.obligations.iter())
            .collect();
        for coordinate in coordinates {
            let Some(decision) = stored
                .conformance()
                .resolution()
                .decisions()
                .get(coordinate)
            else {
                continue;
            };
            if matches!(
                decision.status(),
                FacetStatus::Satisfied | FacetStatus::NotApplicable | FacetStatus::Waived
            ) {
                continue;
            }
            let identity = identities
                .identities()
                .get(coordinate)
                .ok_or("matrix obligation identity")?;
            diagnostics.push(evaluation::evidence_diagnostic(
                &identity.reference(),
                decision,
                stored.evidence(coordinate).is_some(),
            )?);
        }
    }
    let result = MatrixResultDto {
        kind: CommandIdentity::Matrix,
        matrix_kind: kind_name.clone(),
        rows: matrix
            .rows
            .iter()
            .map(|axis| MatrixAxisDto {
                id: axis_id(&axis.key),
                label: axis.label.to_string(),
            })
            .collect(),
        columns: matrix
            .columns
            .iter()
            .map(|axis| MatrixAxisDto {
                id: axis_id(&axis.key),
                label: axis.label.to_string(),
            })
            .collect(),
        cells: matrix
            .cells
            .iter()
            .map(|cell| {
                Ok(MatrixCellDto {
                    row: axis_id(&cell.row),
                    column: axis_id(&cell.column),
                    status: status(cell.value.status),
                    obligations: cell
                        .value
                        .obligations
                        .iter()
                        .map(|key| {
                            identities
                                .identities()
                                .get(key)
                                .map(|identity| identity.reference())
                                .ok_or("matrix obligation identity")
                        })
                        .collect::<Result<_, _>>()?,
                    diagnostic_codes: cell
                        .value
                        .diagnostics
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                })
            })
            .collect::<Result<BTreeSet<_>, Box<dyn Error>>>()?,
    };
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
            human: format!("{kind_name} matrix: {} cells", matrix.cells.len()),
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

fn parse_kind(value: &str) -> Result<MatrixKind, Box<dyn Error>> {
    Ok(match value {
        "conformance" => MatrixKind::Conformance,
        "evidence" => MatrixKind::Evidence,
        "exposure" => MatrixKind::Exposure,
        "release" => MatrixKind::Release,
        "equivalence" => MatrixKind::Equivalence,
        _ => return Err("matrix kind".into()),
    })
}

fn axis_id(value: &MatrixAxisKey) -> String {
    match value {
        MatrixAxisKey::Unit(value) => format!("unit:{value}"),
        MatrixAxisKey::Target(value) => format!("target:{value}"),
        MatrixAxisKey::Facet(value) => format!("facet:{value}"),
        MatrixAxisKey::RequiredCohort => "cohort:required-targets".to_owned(),
        MatrixAxisKey::ReleaseGate => "gate:release".to_owned(),
    }
}

const fn status(value: MatrixStatus) -> FacetStatusDto {
    match value {
        MatrixStatus::NotApplicable => FacetStatusDto::NotApplicable,
        MatrixStatus::Pass => FacetStatusDto::Satisfied,
        MatrixStatus::Conditional => FacetStatusDto::Waived,
        MatrixStatus::Fail => FacetStatusDto::Failed,
        MatrixStatus::Stale => FacetStatusDto::Stale,
        MatrixStatus::Missing => FacetStatusDto::Missing,
        MatrixStatus::Unstable => FacetStatusDto::Unstable,
        MatrixStatus::Unknown => FacetStatusDto::Unknown,
    }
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
