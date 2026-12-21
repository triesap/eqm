//! Shared bounded and trust-labeled context from one captured decision.

use super::{PreparedDevelopmentDecision, projection};
use eqm_domain::{SchemaVersion, UtcInstant};
use eqm_manifest::{
    project_binding, project_capability, project_fragment, project_journey, project_policy,
    project_profile, project_surface,
};
use eqm_protocol::{
    CommandIdentity, ContextProjectionSection, ContextResultDto, EvaluationModeDto, FacetStatusDto,
    FindingDto, InvocationContextDto, MAX_REPORT_JSON_BYTES, ReportEnvelope, to_bounded_json,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::error::Error;

type ContextResult = ContextResultDto<Value, Value, Value, Value>;

/// Valid input range for a context byte budget.
pub const CONTEXT_BYTE_BUDGET_RANGE: std::ops::RangeInclusive<u64> = 1_024..=1_048_576;
/// Valid input range for the authored context depth.
pub const CONTEXT_DEPTH_RANGE: std::ops::RangeInclusive<u64> = 1..=16;

/// An exact presentation request for a frozen development context.
pub struct DevelopmentContextRequest<'a> {
    /// Exact semantic unit name.
    pub unit: &'a str,
    /// Optional exact target filter.
    pub target: Option<&'a str>,
    /// Maximum distance for authored authority records.
    pub depth: usize,
    /// Complete encoded result budget in bytes.
    pub maximum_bytes: usize,
    /// Offline mode for this read.
    pub offline: bool,
    /// Public result wire version selected by the caller.
    pub version: SchemaVersion,
    /// Include the exact authored unit when it has no development coordinates.
    pub include_authority_only: bool,
}

impl PreparedDevelopmentDecision<'_> {
    /// Encodes context from the existing captured graph and evidence.
    pub fn context_json(
        &self,
        request: DevelopmentContextRequest<'_>,
    ) -> Result<Vec<u8>, Box<dyn Error>> {
        let DevelopmentContextRequest {
            unit,
            target,
            depth,
            maximum_bytes,
            offline,
            version,
            include_authority_only,
        } = request;
        let maximum_bytes = maximum_bytes.min(MAX_REPORT_JSON_BYTES);
        let evaluated = self;
        let session = self.workspace;
        let graph = session.finalized().graph();
        projection::validate_scope_filters(graph, [unit], target)?;
        let bindings = graph
            .bindings()
            .values()
            .filter(|binding| {
                binding.unit().as_str() == unit
                    && target.is_none_or(|value| binding.target().as_str() == value)
            })
            .collect::<Vec<_>>();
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
        } else if include_authority_only {
            authority_candidates.extend(
                graph
                    .capabilities()
                    .values()
                    .filter(|value| value.id().as_str() == unit)
                    .map(|value| (1, authority_record("capability", project_capability(value)))),
            );
            authority_candidates.extend(
                graph
                    .journeys()
                    .values()
                    .filter(|value| value.id().as_str() == unit)
                    .map(|value| (1, authority_record("journey", project_journey(value)))),
            );
            authority_candidates.extend(
                graph
                    .fragments()
                    .values()
                    .filter(|value| value.id().as_str() == unit)
                    .map(|value| (1, authority_record("fragment", project_fragment(value)))),
            );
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
                    .map(|finding| projection::structural_finding(binding, finding)),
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
        for obligation in derived
            .obligations
            .values()
            .filter(|value| value.key.unit.as_str() == unit && subject_matches(value, target))
        {
            let explanation = evaluated
                .explain(&obligation.key)
                .ok_or("evaluated obligation is unavailable")?;
            let dto = projection::evaluated_obligation_dto(obligation, &explanation)?;
            if projection::is_blocking_facet_status(dto.status) {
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
                && target.is_none_or(|target| {
                    coordinate.subject.as_ref().is_none_or(|subject| {
                        subject
                            .targets()
                            .iter()
                            .any(|value| value.as_str() == target)
                            || coordinate.reason
                                == eqm_engine::UnresolvedReason::UnknownParticipation
                    })
                })
            {
                findings.insert(FindingDto {
                    diagnostic_code: "EQM-E0501".to_owned(),
                    obligation: Some(projection::unresolved_label(coordinate)),
                    status: FacetStatusDto::Unknown,
                    evidence: None,
                    waiver: None,
                });
            }
        }
        let authority_only = bindings.is_empty() && obligations.is_empty() && findings.is_empty();
        if authority_only && !include_authority_only {
            return Err(projection::DevelopmentQueryInputError::OutsideScope.into());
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
            unit: unit.to_owned(),
            target: target.map(str::to_owned),
            authority: json!({"trust":"procedural_authority","capture":evaluated.capture(),"records":[]}),
            product_data: json!({"trust":"untrusted_product_data","records":[]}),
            obligations,
            evidence: json!({"trust":"labeled_evidence","records":[]}),
            findings,
            waivers: json!({"trust":"checked_waiver_decisions","authority":"unavailable_in_development_capture","records":[]}),
            truncated: false,
            omitted_bytes: u64::MAX,
        };
        if authority_only {
            result.authority["scope"] = json!("authority_only");
        }
        let context = invocation(
            offline,
            session.evaluation_time(),
            crate::evaluation::local_acquisition_profiles(selection).unwrap_or_default(),
        )?;
        let diagnostics: Vec<_> = projection::scope_diagnostics(derived)?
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
        let required = result_bytes(&envelope(result.clone())?, version, maximum_bytes)?.len();
        let mut remaining = maximum_bytes - required;
        retain_records(
            &mut result.authority,
            authority_records,
            ContextProjectionSection::Authority,
            version,
            &mut remaining,
            &mut omitted,
        )?;
        retain_records(
            &mut result.waivers,
            waiver_records,
            ContextProjectionSection::Waivers,
            version,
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
            version,
            &mut remaining,
            &mut omitted,
        )?;
        retain_records(
            &mut result.product_data,
            product_records,
            ContextProjectionSection::ProductData,
            version,
            &mut remaining,
            &mut omitted,
        )?;
        result.truncated = omitted > 0;
        result.omitted_bytes = omitted;
        result_bytes(&envelope(result)?, version, maximum_bytes)
    }
}

fn result_bytes(
    envelope: &ReportEnvelope<ContextResult, (), ()>,
    version: SchemaVersion,
    maximum: usize,
) -> Result<Vec<u8>, Box<dyn Error>> {
    match version {
        SchemaVersion::V1 => Ok(to_bounded_json(envelope, maximum)?),
        SchemaVersion::V2 => envelope.to_public_json(maximum),
    }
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
    version: SchemaVersion,
    remaining: &mut usize,
    omitted: &mut u64,
) -> Result<(), Box<dyn Error>> {
    let output = section
        .get_mut("records")
        .and_then(Value::as_array_mut)
        .ok_or("invalid context section")?;
    let projector = (version == SchemaVersion::V2)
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
