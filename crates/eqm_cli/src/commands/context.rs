//! Bounded, trust-labeled developer and agent context query.

use super::{CommandExecution, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{SessionRequest, prepare};
use eqm_application::query::{DevelopmentContextRequest, prepare_development_decision};
use eqm_domain::{SchemaVersion, UtcInstant};
use eqm_protocol::MAX_REPORT_JSON_BYTES;
use std::error::Error;
use std::path::Path;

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
    let request =
        SessionRequest::new(parsed.global, parsed.command.name).with_evaluation_time(instant);
    let session = prepare(&request, start)?;
    let graph = session.finalized().graph();
    evaluation::validate_scope_filters(graph, [unit.as_str()], target.as_deref())?;
    let selection =
        evaluation::selection_request_with_scopes(policy.as_deref(), &profiles, &scenarios)?;
    let evaluated = prepare_development_decision(&session, &selection)?;
    let bytes = evaluated.context_json(DevelopmentContextRequest {
        unit: &unit,
        target: target.as_deref(),
        depth,
        maximum_bytes: markdown_budget,
        offline,
        version: if legacy_mcp_report {
            SchemaVersion::V1
        } else {
            SchemaVersion::V2
        },
        include_authority_only: false,
    })?;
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

fn option_value<'a>(parsed: &'a ParsedCli, name: &str) -> Option<&'a str> {
    parsed.command.options.get(name)?.first()?.as_deref()
}

fn number_option(parsed: &ParsedCli, name: &str, default: usize) -> Result<usize, Box<dyn Error>> {
    option_value(parsed, name).map_or(Ok(default), |value| Ok(value.parse()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ParseOutcome, parse};
    use crate::{cli::OutputFormat, renderer::render};
    use serde_json::Value;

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
