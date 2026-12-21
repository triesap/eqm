//! Bounded, trust-labeled developer and agent context query.

use super::{CommandExecution, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{SessionRequest, prepare};
use eqm_application::query::prepare_development_decision;
use eqm_domain::UtcInstant;
use eqm_manifest::{
    project_binding, project_capability, project_journey, project_policy, project_profile,
    project_surface,
};
use eqm_protocol::ContextProjectionSection;
use eqm_protocol::{
    CommandIdentity, ContextResultDto, EvaluationModeDto, FacetStatusDto, FindingDto,
    InvocationContextDto, MAX_REPORT_JSON_BYTES, ReportEnvelope, to_bounded_json,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::error::Error;
use std::path::Path;

type ContextResult = ContextResultDto<Value, Value, Value, Value>;
const MARKDOWN_HEAD: &str = "# EQM Context\n\n```json\n";
const MARKDOWN_TAIL: &str = "\n```";

/// Builds one bounded read-only context document.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    execute_at(parsed, start, None)
}

pub(crate) fn execute_at(
    parsed: ParsedCli,
    start: &Path,
    instant: Option<UtcInstant>,
) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let legacy_mcp_report = parsed.global.legacy_mcp_report;
    let profiles = parsed.global.profiles.clone();
    let scenarios = parsed.global.scenarios.clone();
    let policy = parsed.global.policy.clone();
    let unit = parsed.command.operands[0].clone();
    let target = option_value(&parsed, "--target").map(ToOwned::to_owned);
    let maximum = number_option(&parsed, "--max-bytes", 65_536)?.min(MAX_REPORT_JSON_BYTES);
    let json_budget = maximum
        .checked_sub(1)
        .ok_or(eqm_protocol::BoundedJsonError::LimitExceeded)?;
    let markdown_budget = json_budget
        .checked_sub(MARKDOWN_HEAD.len() + MARKDOWN_TAIL.len())
        .ok_or(eqm_protocol::BoundedJsonError::LimitExceeded)?;
    let depth = number_option(&parsed, "--max-depth", 4)?;
    let request = match instant {
        Some(instant) => SessionRequest::at(parsed.global, parsed.command.name, instant),
        None => SessionRequest::new(parsed.global, parsed.command.name),
    };
    let session = prepare(&request, start)?;
    let graph = session.finalized().graph();
    evaluation::validate_scope_filters(graph, [unit.as_str()], target.as_deref())?;
    let bindings = graph
        .bindings()
        .values()
        .filter(|binding| {
            binding.unit().as_str() == unit
                && target
                    .as_deref()
                    .is_none_or(|value| binding.target().as_str() == value)
        })
        .collect::<Vec<_>>();
    let request =
        evaluation::selection_request_with_scopes(policy.as_deref(), &profiles, &scenarios)?;
    let evaluated = prepare_development_decision(&session, &request)?;
    let selection = evaluated.scope().selection();
    let derived = evaluated.scope().derivation();

    let mut authority_candidates = Vec::new();
    if let Some(surface) = graph
        .surfaces()
        .values()
        .find(|value| value.id().as_str() == unit)
    {
        let journey = graph.journeys().get(surface.journey()).ok_or("journey")?;
        let capability = graph
            .capabilities()
            .get(journey.capability())
            .ok_or("capability")?;
        authority_candidates.extend([
            (
                3usize,
                authority_record("capability", project_capability(capability)),
            ),
            (2, authority_record("journey", project_journey(journey))),
            (1, authority_record("surface", project_surface(surface))),
        ]);
    }
    authority_candidates.push((
        2,
        authority_record("policy", project_policy(selection.policy())),
    ));
    for selected in selection.profiles().values() {
        let profile = graph
            .profiles()
            .get(&(selected.id().clone(), selected.revision()))
            .ok_or("profile")?;
        authority_candidates.push((2, authority_record("profile", project_profile(profile))));
    }

    let mut product_records = Vec::new();
    let mut evidence_records = Vec::new();
    let mut findings = BTreeSet::new();
    let structure = evaluated.structure();
    for binding in &bindings {
        authority_candidates.push((1, authority_record("binding", project_binding(binding))));
        let report = structure
            .reports()
            .get(binding.id())
            .ok_or("binding structure")?;
        findings.extend(
            report
                .findings
                .iter()
                .map(|finding| evaluation::structural_finding(binding, finding)),
        );
        for artifact in binding.artifacts().values().values() {
            product_records.push(json!({
                "trust": "untrusted_product_path",
                "target": binding.target().as_str(),
                "role": artifact.role().as_str(),
                "path": artifact.path().as_str(),
                "symbol": artifact.symbol().map(|value| value.as_str()),
            }));
        }
        for evidence in binding.evidence().values() {
            evidence_records.push(json!({
                "trust": "unverified_evidence_declaration",
                "target": binding.target().as_str(),
                "id": evidence.id().as_str(),
                "kind": evidence.kind().as_str(),
                "runner": evidence.runner().map(|value| value.as_str()),
                "requirements": evidence.requirements().iter().map(|value| value.as_str()).collect::<Vec<_>>(),
                "facets": evidence.facets().iter().map(|value| value.as_str()).collect::<Vec<_>>(),
            }));
        }
    }
    let mut obligations = BTreeSet::new();
    let mut waiver_records = Vec::new();
    let mut visible_explanations = Vec::new();
    for obligation in derived.obligations.values().filter(|value| {
        value.key.unit.as_str() == unit && subject_matches(value, target.as_deref())
    }) {
        let explanation = evaluated
            .explain(&obligation.key)
            .ok_or("evaluated obligation is unavailable")?;
        let dto = evaluation::evaluated_obligation_dto(obligation, &explanation)?;
        if !matches!(
            dto.status,
            FacetStatusDto::Satisfied | FacetStatusDto::Waived | FacetStatusDto::NotApplicable
        ) {
            findings.insert(FindingDto {
                diagnostic_code: "EQM-E0500".to_owned(),
                obligation: Some(dto.id.clone()),
                status: dto.status,
                evidence: explanation
                    .references
                    .and_then(|values| values.first())
                    .map(ToString::to_string),
                waiver: dto.waiver.clone(),
            });
        }
        if let Some(waiver) = &dto.waiver {
            waiver_records.push(
                json!({"trust":"checked_contributing_waiver", "id":waiver, "obligation":dto.id}),
            );
        }
        visible_explanations.push(explanation);
        obligations.insert(dto);
    }
    for coordinate in &derived.unresolved {
        if coordinate.unit.as_str() == unit
            && !matches!(
                coordinate.reason,
                eqm_engine::UnresolvedReason::NotApplicable
                    | eqm_engine::UnresolvedReason::UnmatchedPolicy
            )
            && target.as_deref().is_none_or(|target| {
                coordinate.subject.as_ref().is_none_or(|subject| {
                    subject
                        .targets()
                        .iter()
                        .any(|value| value.as_str() == target)
                        || coordinate.reason == eqm_engine::UnresolvedReason::UnknownParticipation
                })
            })
        {
            findings.insert(FindingDto {
                diagnostic_code: "EQM-E0501".to_owned(),
                obligation: Some(evaluation::unresolved_label(coordinate)),
                status: FacetStatusDto::Unknown,
                evidence: None,
                waiver: None,
            });
        }
    }
    if bindings.is_empty() && obligations.is_empty() && findings.is_empty() {
        return Err("context unit did not resolve to selected scope".into());
    }
    let mut omitted = 0u64;
    let mut authority_records = Vec::new();
    for (distance, record) in authority_candidates {
        if distance <= depth {
            authority_records.push(record);
        } else {
            omitted = omitted
                .saturating_add(to_bounded_json(&record, MAX_REPORT_JSON_BYTES)?.len() as u64);
        }
    }
    let mut result = ContextResult {
        kind: CommandIdentity::Context,
        unit: unit.clone(),
        target: target.clone(),
        authority: json!({"trust":"procedural_authority","capture":evaluated.capture(),"records":[]}),
        product_data: json!({"trust":"untrusted_product_data","records":[]}),
        obligations,
        evidence: json!({"trust":"labeled_evidence","records":[]}),
        findings,
        waivers: json!({"trust":"checked_waiver_decisions","authority":"unavailable_in_development_capture","records":[]}),
        truncated: false,
        omitted_bytes: u64::MAX,
    };
    let context = invocation(
        offline,
        session.evaluation_time(),
        eqm_application::evaluation::local_acquisition_profiles(selection).unwrap_or_default(),
    )?;
    let diagnostics: Vec<_> = evaluation::scope_diagnostics(derived)?
        .iter()
        .map(eqm_protocol::DiagnosticDto::from_domain)
        .collect();
    let envelope = |result| {
        ReportEnvelope::new(
            CommandIdentity::Context,
            Some(session.workspace_digest()),
            context.clone(),
            Some(result),
            diagnostics.clone(),
        )
    };
    // Reserve the complete envelope and required scope first. The initial
    // fields reserve the longest possible representations of the omission state.
    let required = crate::renderer::result_bytes(
        &envelope(result.clone())?,
        legacy_mcp_report,
        markdown_budget,
    )?
    .len();
    let mut remaining = markdown_budget - required;
    retain_records(
        &mut result.authority,
        authority_records,
        ContextProjectionSection::Authority,
        legacy_mcp_report,
        &mut remaining,
        &mut omitted,
    )?;
    retain_records(
        &mut result.waivers,
        waiver_records,
        ContextProjectionSection::Waivers,
        legacy_mcp_report,
        &mut remaining,
        &mut omitted,
    )?;
    let observed_records = visible_explanations.iter().flat_map(|explanation| {
        explanation
            .observations
            .into_iter()
            .flatten()
            .map(|(receipt, disposition)| {
                let mut record = receipt.describe(*disposition);
                record["obligation"] = json!(explanation.reference);
                record
            })
    });
    retain_records(
        &mut result.evidence,
        observed_records.chain(evidence_records),
        ContextProjectionSection::Evidence,
        legacy_mcp_report,
        &mut remaining,
        &mut omitted,
    )?;
    retain_records(
        &mut result.product_data,
        product_records,
        ContextProjectionSection::ProductData,
        legacy_mcp_report,
        &mut remaining,
        &mut omitted,
    )?;
    result.truncated = omitted > 0;
    result.omitted_bytes = omitted;
    let bytes =
        crate::renderer::result_bytes(&envelope(result)?, legacy_mcp_report, markdown_budget)?;
    let compact = std::str::from_utf8(&bytes)?;
    let markdown = format!("{MARKDOWN_HEAD}{compact}{MARKDOWN_TAIL}");
    Ok(CommandExecution {
        payload: OutputPayload {
            human: format!("context for {unit}"),
            json: serde_json::from_slice(&bytes)?,
            sarif: None,
            markdown: Some(markdown),
        },
        exit_code: 0,
    })
}

fn authority_record(kind: &str, entity: Value) -> Value {
    json!({"kind":kind,"provenance":"authored_semantic_authority","embedded_text_trust":"untrusted_product_data","entity":entity})
}

fn subject_matches(obligation: &eqm_engine::Obligation, target: Option<&str>) -> bool {
    target.is_none_or(|target| {
        obligation
            .key
            .subject
            .targets()
            .iter()
            .any(|value| value.as_str() == target)
    })
}

fn retain_records(
    section: &mut Value,
    records: impl IntoIterator<Item = Value>,
    projection: ContextProjectionSection,
    legacy_mcp_report: bool,
    remaining: &mut usize,
    omitted: &mut u64,
) -> Result<(), Box<dyn Error>> {
    let output = section
        .get_mut("records")
        .and_then(Value::as_array_mut)
        .ok_or("invalid context section")?;
    let projector = (!legacy_mcp_report)
        .then(|| projection.projector())
        .transpose()?;
    for record in records {
        let record = match &projector {
            Some(project) => project(record)?,
            None => record,
        };
        let record_bytes = to_bounded_json(&record, MAX_REPORT_JSON_BYTES)?.len();
        let cost = record_bytes + usize::from(!output.is_empty());
        if let Some(new_remaining) = remaining.checked_sub(cost) {
            *remaining = new_remaining;
            output.push(record);
        } else {
            *omitted = omitted.saturating_add(record_bytes as u64);
        }
    }
    Ok(())
}

fn option_value<'a>(parsed: &'a ParsedCli, name: &str) -> Option<&'a str> {
    parsed.command.options.get(name)?.first()?.as_deref()
}

fn number_option(parsed: &ParsedCli, name: &str, default: usize) -> Result<usize, Box<dyn Error>> {
    option_value(parsed, name).map_or(Ok(default), |value| Ok(value.parse()?))
}

fn invocation(
    offline: bool,
    instant: UtcInstant,
    profiles: Vec<eqm_protocol::ProfileValueDto>,
) -> Result<InvocationContextDto<(), ()>, Box<dyn Error>> {
    Ok(InvocationContextDto::new(
        EvaluationModeDto::Development,
        profiles,
        None,
        None,
        offline,
        instant,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ParseOutcome, parse};
    use crate::{cli::OutputFormat, renderer::render};

    fn example_context(root: &Path, budget: &str) -> Result<CommandExecution, Box<dyn Error>> {
        let ParseOutcome::Run(parsed) = parse([
            "context",
            "account.create.signup.identifier",
            "--target",
            "android",
            "--max-bytes",
            budget,
            "--max-depth",
            "4",
            "--format",
            "markdown",
            "--no-progress",
        ])?
        else {
            return Err("unexpected help".into());
        };
        execute(parsed, root)
    }

    #[test]
    fn context_is_bounded_trust_labeled_and_nonexecuting() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let result = example_context(root, "4096")?;
        assert_eq!(result.exit_code, 0);
        for format in [OutputFormat::Json, OutputFormat::Markdown] {
            assert!(render(&result.payload, format)?.bytes().len() <= 4096);
        }
        let markdown = result.payload.markdown.as_ref().ok_or("markdown")?;
        assert!(markdown.contains("procedural_authority"));
        assert!(markdown.contains("untrusted_product_data"));
        let document = markdown
            .strip_prefix(MARKDOWN_HEAD)
            .and_then(|value| value.strip_suffix(MARKDOWN_TAIL))
            .ok_or("bounded Markdown envelope")?;
        let markdown: Value = serde_json::from_str(document)?;
        assert_eq!(markdown, result.payload.json);
        assert!(
            markdown["diagnostics"]
                .as_array()
                .ok_or("scope diagnostics")?
                .iter()
                .any(|item| item["code"] == "EQM-E0501")
        );
        let complete = example_context(root, "65536")?;
        let bounded = &result.payload.json["result"];
        let complete = &complete.payload.json["result"];
        assert_eq!(bounded["obligations"], complete["obligations"]);
        assert_eq!(bounded["findings"], complete["findings"]);
        assert_eq!(bounded["truncated"], true);
        assert!(
            bounded["omitted_bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0)
        );
        match example_context(root, "1024") {
            Err(error) => assert!(matches!(
                error.downcast_ref::<eqm_protocol::BoundedJsonError>(),
                Some(eqm_protocol::BoundedJsonError::LimitExceeded)
            )),
            Ok(_) => return Err("incomplete required context was accepted".into()),
        }
        Ok(())
    }
}
