//! Stable workspace-independent diagnostic registry query.

use super::{CommandExecution, evaluation};
use crate::cli::{ParsedCli, parse_capture_time};
use crate::renderer::OutputPayload;
use crate::session::{SessionRequest, prepare};
use eqm_application::query::prepare_development_decision;
use eqm_domain::{DiagnosticCode, UtcInstant};
use eqm_engine::explain_diagnostic;
use eqm_protocol::{
    CommandIdentity, EvaluationModeDto, ExplainResultDto, InvocationContextDto, ReportEnvelope,
};
use std::error::Error;
use std::path::Path;

const MAX_EXPLANATION_DETAIL_BYTES: usize = 32_768;

/// Explains an exact obligation in the selected workspace or a diagnostic code.
pub fn execute_workspace(
    parsed: ParsedCli,
    start: &Path,
) -> Result<CommandExecution, Box<dyn Error>> {
    let Some((reference, digest)) = parsed.command.operands.first().and_then(|value| {
        value
            .strip_prefix("eqm:v2:obligation:")
            .map(|digest| (value, digest))
    }) else {
        return execute(parsed);
    };
    digest.parse::<eqm_domain::Sha256Digest>()?;
    let reference = reference.clone();
    let offline = parsed.global.offline;
    let legacy_mcp_report = parsed.global.legacy_mcp_report;
    let input = evaluation::selection_request_with_scopes(
        parsed.global.policy.as_deref(),
        &parsed.global.profiles,
        &parsed.global.scenarios,
    )?;
    let capture = parsed
        .command
        .options
        .get("--capture")
        .and_then(|value| value.first())
        .and_then(Option::as_deref);
    let request = if let Some(capture) = capture {
        let instant = parse_capture_time(capture).ok_or("invalid canonical capture identity")?;
        SessionRequest::at(parsed.global, parsed.command.name, instant)
    } else {
        SessionRequest::new(parsed.global, parsed.command.name)
    };
    let session = prepare(&request, start)?;
    let evaluated = prepare_development_decision(&session, &input)?;
    if capture.is_some_and(|capture| evaluated.capture()["identity"].as_str() != Some(capture)) {
        return Err("captured development evaluation is unavailable for the current inputs".into());
    }
    let explanation = evaluated
        .explain_reference(&reference)
        .ok_or("obligation reference is unavailable in the exact selected scope")?;
    let obligation = evaluated
        .scope()
        .derivation()
        .obligations
        .get(explanation.coordinate)
        .ok_or("evaluated obligation is missing from the frozen scope")?;
    if explanation.observations.is_some_and(|records| {
        records
            .keys()
            .try_fold(MAX_EXPLANATION_DETAIL_BYTES, |remaining, receipt| {
                remaining.checked_sub(receipt.json_size_bound())
            })
            .is_none()
    }) {
        return Err(eqm_protocol::BoundedJsonError::LimitExceeded.into());
    }
    let dto = evaluation::evaluated_obligation_dto(obligation, &explanation)?;
    let observations = explanation
        .observations
        .into_iter()
        .flatten()
        .map(|(receipt, disposition)| receipt.describe(*disposition))
        .collect::<Vec<_>>();
    let (obligation, capture) = if legacy_mcp_report {
        (serde_json::to_value(dto)?, evaluated.capture().clone())
    } else {
        (
            eqm_protocol::project_obligation_v2(&dto)?,
            eqm_protocol::project_context_capture_v2(evaluated.capture().clone())?,
        )
    };
    let detail = serde_json::json!({
        "obligation": obligation,
        "capture": capture,
        "reasons": format!("{:?}", explanation.decision.reasons()),
        "observations": observations,
    });
    let explanation = String::from_utf8(eqm_protocol::to_bounded_json(
        &detail,
        MAX_EXPLANATION_DETAIL_BYTES,
    )?)?;
    finish(
        &reference,
        Some(session.workspace_digest()),
        offline,
        legacy_mcp_report,
        session.evaluation_time(),
        eqm_application::evaluation::local_acquisition_profiles(evaluated.scope().selection())
            .unwrap_or_default(),
        Some(ExplainResultDto {
            kind: CommandIdentity::Explain,
            code: reference.clone(),
            title: "Evaluated obligation".to_owned(),
            authority: "selected development policy and captured local evidence".to_owned(),
            explanation,
            remediation:
                "Review the exact obligation and evidence dispositions shown in the decision."
                    .to_owned(),
        }),
    )
}

/// Explains one exact allocated and registered diagnostic code.
pub fn execute(parsed: ParsedCli) -> Result<CommandExecution, Box<dyn Error>> {
    let raw = parsed
        .command
        .operands
        .first()
        .ok_or("diagnostic code required")?;
    let code = raw.parse::<DiagnosticCode>();
    let descriptor = code
        .ok()
        .and_then(|value| explain_diagnostic(value).ok().flatten());
    let result = descriptor.map(|value| ExplainResultDto {
        kind: CommandIdentity::Explain,
        code: value.code.to_string(),
        title: value.title.to_owned(),
        authority: value.authority.to_owned(),
        explanation: value.explanation.to_owned(),
        remediation: value.remediation.to_owned(),
    });
    if result.is_none() && !parsed.global.legacy_mcp_report {
        return Err(crate::cli::usage("unknown diagnostic code").into());
    }
    finish(
        raw,
        None,
        parsed.global.offline,
        parsed.global.legacy_mcp_report,
        evaluated_at()?,
        Vec::new(),
        result,
    )
}

fn finish(
    raw: &str,
    workspace: Option<eqm_domain::Sha256Digest>,
    offline: bool,
    legacy_mcp_report: bool,
    evaluated_at: UtcInstant,
    profiles: Vec<eqm_protocol::ProfileValueDto>,
    result: Option<ExplainResultDto>,
) -> Result<CommandExecution, Box<dyn Error>> {
    let envelope = ReportEnvelope::new(
        CommandIdentity::Explain,
        workspace,
        InvocationContextDto::<(), ()>::new(
            EvaluationModeDto::Development,
            profiles,
            None,
            None,
            offline,
            evaluated_at,
        )?,
        result.clone(),
        Vec::new(),
    )?;
    let human = result.as_ref().map_or_else(
        || format!("diagnostic not found: {raw}"),
        |value| {
            format!(
                "{}: {}\nauthority: {}\n{}\nremediation: {}",
                value.code, value.title, value.authority, value.explanation, value.remediation
            )
        },
    );
    Ok(CommandExecution {
        payload: OutputPayload {
            human,
            json: serde_json::from_slice(&crate::renderer::result_bytes(
                &envelope,
                legacy_mcp_report,
                eqm_protocol::MAX_REPORT_JSON_BYTES,
            )?)?,
            sarif: None,
            markdown: None,
        },
        exit_code: if result.is_some() { 0 } else { 2 },
    })
}

fn evaluated_at() -> Result<UtcInstant, Box<dyn Error>> {
    Ok(eqm_application::host_evaluation_second()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{GlobalOptions, ParsedCommand};
    use std::collections::BTreeMap;

    fn parsed(code: &str) -> ParsedCli {
        ParsedCli {
            global: GlobalOptions::default(),
            command: ParsedCommand {
                name: crate::cli::CommandName::Explain,
                operands: vec![code.to_owned()],
                options: BTreeMap::new(),
            },
        }
    }

    #[test]
    fn every_registered_code_is_explainable_and_unknown_is_usage() -> Result<(), Box<dyn Error>> {
        for descriptor in eqm_engine::diagnostic_registry()? {
            let execution = execute(parsed(&descriptor.code.to_string()))?;
            assert_eq!(execution.exit_code, 0);
            assert!(execution.payload.human.contains(descriptor.title));
        }
        for query in ["EQM-E0400", "invalid"] {
            assert!(
                execute(parsed(query))
                    .err()
                    .is_some_and(|error| error.is::<crate::cli::UsageError>())
            );
            let mut legacy = parsed(query);
            legacy.global.legacy_mcp_report = true;
            assert_eq!(execute(legacy)?.exit_code, 2);
        }
        Ok(())
    }

    #[test]
    fn canonical_obligation_reference_from_another_scope_is_unavailable()
    -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let digest = eqm_domain::Sha256Digest::hash_content(b"unrelated obligation scope");
        let reference = format!("eqm:v2:obligation:{digest}");
        let result = execute_workspace(parsed(&reference), repository.path());
        match result {
            Ok(_) => return Err("an unrelated obligation reference obtained a decision".into()),
            Err(error) => assert_eq!(
                error.to_string(),
                "obligation reference is unavailable in the exact selected scope"
            ),
        }
        Ok(())
    }
}
