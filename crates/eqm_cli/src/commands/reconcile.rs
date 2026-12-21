//! Read-only reconciliation of authored exposure declarations and prepared inventory.

use super::{CommandExecution, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{SessionRequest, prepare};
use eqm_application::inventory::read_inventory_claim;
use eqm_application::{prepare_inventory_facts, reconcile_prepared_inventory_exposure};
use eqm_domain::{IntendedExposureState, RepoPath, SelectorText, TargetId, UtcInstant};
use eqm_engine::{
    ConformanceFact, ExpectedExposure, ExposureComparison, ExposureReconciliation,
    ObservedExposure, TruthValue, evaluate_applicability,
};
use eqm_protocol::{
    CommandIdentity, EvaluationModeDto, ExposureComparisonDto, ExposureFactDto,
    InvocationContextDto, ReconcileResultV2Dto, ReportEnvelope,
};
use eqm_runner::InventoryExposureInput;
use std::collections::BTreeSet;
use std::error::Error;
use std::path::Path;

/// Reconciles prepared declarations and optional inventory without discovery.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let profiles = parsed.global.profiles.clone();
    let scenarios = parsed.global.scenarios.clone();
    let policy = parsed.global.policy.clone();
    let target = option(&parsed, "--target")
        .ok_or("target required")?
        .to_owned();
    let unit = option(&parsed, "--unit").map(str::to_owned);
    let inventory_path = option(&parsed, "--inventory")
        .map(RepoPath::new)
        .transpose()?;
    let request = SessionRequest::new(parsed.global, parsed.command.name);
    let session = prepare(&request, start)?;
    let target_id = TargetId::new(target.as_str())?;
    if !session
        .finalized()
        .graph()
        .targets()
        .contains_key(&target_id)
    {
        return Err(format!("target `{target}` was not found").into());
    }
    let (selection, derived) =
        evaluation::derive_with_policy(&session, policy.as_deref(), &profiles, &scenarios)?;
    let applicability =
        eqm_application::applicability_context(session.finalized().graph(), &selection)?;
    let observation = inventory_path
        .as_ref()
        .map(|path| {
            read_inventory_claim(
                session.repository_root(),
                session.finalized().graph(),
                path,
                &target_id,
                None,
            )
        })
        .transpose()?;
    // Imported subject/completeness remain claims. No independent expected
    // subject, configured time/trust policy or verifier is available here.
    let prepared_inventory = prepare_inventory_facts(
        observation.as_ref().map(|loaded| &loaded.observation),
        observation.as_ref().map(|loaded| loaded.bytes.as_slice()),
        None,
        None,
        session.evaluation_time(),
        None,
    );
    let mut facts = BTreeSet::new();
    let mut comparisons = BTreeSet::new();
    for binding in session
        .finalized()
        .graph()
        .bindings()
        .values()
        .filter(|binding| {
            binding.target() == &target_id
                && unit
                    .as_deref()
                    .is_none_or(|unit| binding.unit().as_str() == unit)
        })
    {
        for exposure in binding.exposures() {
            let truth = evaluate_applicability(exposure.applicability(), &applicability)?;
            let expected = match (truth, exposure.state()) {
                (TruthValue::True, IntendedExposureState::Required) => ExpectedExposure::Required,
                (TruthValue::True, IntendedExposureState::Prohibited) => {
                    ExpectedExposure::Prohibited
                }
                (TruthValue::False | TruthValue::Unknown, _) => ExpectedExposure::Unknown,
            };
            let (kind, key) = exposure.route().map_or_else(
                || ("surface", exposure.surface().as_str()),
                |route| ("route", route.as_str()),
            );
            let input = InventoryExposureInput {
                expected,
                declared: ObservedExposure::True,
                enabled: ObservedExposure::Unknown,
                released: ObservedExposure::Unknown,
                conformant: ConformanceFact::Unknown,
            };
            let reconciled = reconcile_prepared_inventory_exposure(
                input,
                &prepared_inventory,
                &SelectorText::new(kind)?,
                &SelectorText::new(key)?,
            );
            append_records(
                &mut facts,
                &mut comparisons,
                &format!("{}:{}:{kind}:{key}", binding.unit(), exposure.surface()),
                &reconciled,
                observation.is_some(),
            );
        }
    }
    let inventory = prepared_inventory.assessment_dto();
    let human = if observation.is_some() {
        "exposure reconciliation completed with unverified inventory"
    } else {
        "exposure reconciliation completed without inventory"
    };
    let result = ReconcileResultV2Dto {
        kind: CommandIdentity::Reconcile,
        target,
        unit,
        inventory,
        facts,
        comparisons,
    };
    let envelope = ReportEnvelope::new(
        CommandIdentity::Reconcile,
        Some(session.workspace_digest()),
        context(offline, session.evaluation_time())?,
        Some(result),
        evaluation::scope_diagnostics(&derived)?
            .iter()
            .map(eqm_protocol::DiagnosticDto::from_domain)
            .collect(),
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human: human.to_owned(),
            json: serde_json::from_slice(
                &envelope.to_public_json(eqm_protocol::MAX_REPORT_JSON_BYTES)?,
            )?,
            sarif: None,
            markdown: None,
        },
        exit_code: 0,
    })
}

fn append_records(
    facts: &mut BTreeSet<ExposureFactDto>,
    comparisons: &mut BTreeSet<ExposureComparisonDto>,
    coordinate: &str,
    value: &ExposureReconciliation,
    has_inventory: bool,
) {
    let values = [
        (
            "expected",
            expected(value.facts.expected),
            "contract_policy",
            "repository_authority",
        ),
        (
            "declared",
            observed(value.facts.declared),
            "binding",
            "repository_authority",
        ),
        (
            "discovered",
            observed(value.facts.discovered),
            if has_inventory {
                "inventory"
            } else {
                "not_prepared"
            },
            if has_inventory {
                "untrusted_adapter_output"
            } else {
                "unknown"
            },
        ),
        (
            "enabled",
            observed(value.facts.enabled),
            "not_prepared",
            "unknown",
        ),
        (
            "released",
            observed(value.facts.released),
            "not_prepared",
            "unknown",
        ),
        (
            "conformant",
            conformance(value.facts.conformant),
            "not_prepared",
            "unknown",
        ),
    ];
    for (name, value, source, trust) in values {
        facts.insert(ExposureFactDto {
            name: format!("{coordinate}:{name}"),
            value: value.to_owned(),
            source: source.to_owned(),
            freshness: if source == "not_prepared" || name == "discovered" {
                "unknown"
            } else {
                "current"
            }
            .to_owned(),
            effective_trust: trust.to_owned(),
        });
    }
    for (fact, fact_value, result) in [
        ("declared", value.facts.declared, value.declared),
        ("discovered", value.facts.discovered, value.discovered),
        ("enabled", value.facts.enabled, value.enabled),
        ("released", value.facts.released, value.released),
    ] {
        comparisons.insert(ExposureComparisonDto {
            fact: format!("{coordinate}:{fact}"),
            expected: expected(value.facts.expected).to_owned(),
            observed: observed(fact_value).to_owned(),
            result: comparison(result).to_owned(),
        });
    }
}

const fn expected(value: ExpectedExposure) -> &'static str {
    match value {
        ExpectedExposure::Required => "required",
        ExpectedExposure::Prohibited => "prohibited",
        ExpectedExposure::Unknown => "unknown",
    }
}

const fn observed(value: ObservedExposure) -> &'static str {
    match value {
        ObservedExposure::True => "true",
        ObservedExposure::False => "false",
        ObservedExposure::Unknown => "unknown",
    }
}

const fn conformance(value: ConformanceFact) -> &'static str {
    match value {
        ConformanceFact::True => "true",
        ConformanceFact::Conditional => "conditional",
        ConformanceFact::False => "false",
        ConformanceFact::Unknown => "unknown",
    }
}

const fn comparison(value: ExposureComparison) -> &'static str {
    match value {
        ExposureComparison::Match => "match",
        ExposureComparison::Mismatch => "mismatch",
        ExposureComparison::Unknown => "unknown",
    }
}

fn option<'a>(parsed: &'a ParsedCli, name: &str) -> Option<&'a str> {
    parsed
        .command
        .options
        .get(name)
        .and_then(|values| values.first())
        .and_then(Option::as_deref)
}

fn context(
    offline: bool,
    instant: UtcInstant,
) -> Result<InvocationContextDto<(), ()>, Box<dyn Error>> {
    Ok(InvocationContextDto::new(
        EvaluationModeDto::Development,
        Vec::new(),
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
    use std::fs;

    #[test]
    fn declarations_reconcile_without_implicit_discovery() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let before = fs::read_dir(root.join(".eqm"))
            .ok()
            .map(|entries| entries.count());
        let ParseOutcome::Run(parsed) = parse([
            "reconcile",
            "--target",
            "android",
            "--format",
            "json",
            "--no-progress",
        ])?
        else {
            return Err("unexpected help".into());
        };
        let execution = execute(parsed, root)?;
        assert_eq!(execution.exit_code, 0);
        assert_eq!(execution.payload.json["command"], "reconcile");
        let assessment = &execution.payload.json["result"]["inventory"];
        assert_eq!(assessment["status"], "unknown");
        assert!(assessment.get("completeness").is_none());
        assert!(assessment.get("raw_digest").is_none());
        assert!(
            execution.payload.json["result"]["facts"]
                .as_array()
                .is_some_and(|facts| facts.iter().any(|fact| {
                    fact["name"]
                        .as_str()
                        .is_some_and(|name| name.ends_with(":discovered"))
                        && fact["value"] == "unknown"
                }))
        );
        let after = fs::read_dir(root.join(".eqm"))
            .ok()
            .map(|entries| entries.count());
        assert_eq!(before, after);
        Ok(())
    }

    #[test]
    fn locked_static_inventory_stays_unverified_and_reconciliation_preserves_authority()
    -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let adapter_digest = eqm_domain::Sha256Digest::hash_content(b"adapter-fixture").to_string();
        let binding_path = root.join("eqm/bindings/android.auth_signup.toml");
        let mut binding = fs::read_to_string(&binding_path)?;
        binding.push_str(
            "\n[[exposures]]\nsurface = \"account.create.signup.identifier\"\nstate = \"required\"\nroute = \"restore\"\n",
        );
        fs::write(&binding_path, &binding)?;
        let mut lock = fs::read_to_string(root.join("eqm.lock"))?;
        lock.push_str(&format!(
            "\n[[adapters]]\nid = \"adapter.test\"\nversion = \"1.0.0\"\nsource = \"https://example.com/adapters/test\"\nresolved = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\ndigest = \"{adapter_digest}\"\nprotocol = 1\n"
        ));
        fs::write(root.join("eqm.lock"), lock)?;
        let authored = fs::read(root.join("eqm.toml"))?;
        let locked = fs::read(root.join("eqm.lock"))?;
        let request = SessionRequest::new(Default::default(), crate::cli::CommandName::Reconcile);
        let session = prepare(&request, root)?;
        let target = TargetId::new("android")?;

        // A fully valid locked inventory. `build_id`/`artifact_digest` are
        // present as null because the v1 subject DTO serializes absent options
        // as null, and the canonical digest is computed over that form.
        let mut inventory = serde_json::json!({
            "schema": eqm_protocol::INVENTORY_SCHEMA.to_string(),
            "adapter": "adapter.test",
            "adapter_digest": adapter_digest,
            "subject": {
                "repository": "https://example.com/product/android",
                "repository_id_digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "scope": {"kind": "target", "target": "android"},
                "source_commit": "a".repeat(40),
                "build_id": serde_json::Value::Null,
                "artifact_digest": serde_json::Value::Null,
                "target_configuration_digest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            },
            "target": "android",
            "generated_at": "2026-08-07T12:00:00Z",
            "completeness": "complete",
            "entries": [{
                "kind": "route",
                "key": "home",
                "attributes": {"enabled": {"type": "boolean", "value": true}},
                "source": "src/home.ts"
            }],
            "diagnostics": []
        });
        set_inventory_digest(&mut inventory)?;
        let valid_text = serde_json::to_string(&inventory)?;
        fs::write(root.join("inventory.valid.json"), &valid_text)?;

        // The positive control genuinely succeeds at the locked-adapter ingress.
        let graph = session.finalized().graph();
        let valid = read_inventory_claim(
            root,
            graph,
            &RepoPath::new("inventory.valid.json")?,
            &target,
            None,
        )?;
        assert!(valid.observation.inventory().is_some());
        assert!(!valid.observation.can_prove_absence());

        // The actual consuming command must not infer current verified product
        // facts from either a complete absent claim or a present exact route.
        let exposure = session
            .finalized()
            .graph()
            .bindings()
            .values()
            .filter(|binding| binding.target() == &target)
            .flat_map(|binding| binding.exposures())
            .next()
            .ok_or("exposure")?;
        let (kind, key) = exposure.route().map_or_else(
            || ("surface", exposure.surface().as_str()),
            |route| ("route", route.as_str()),
        );
        let validator = jsonschema::draft202012::new(&eqm_protocol::command_result_schema_v2()?)?;
        for (completeness, present) in [
            ("complete", false),
            ("complete", true),
            ("partial", false),
            ("partial", true),
        ] {
            let mut claim = inventory.clone();
            claim["completeness"] = serde_json::json!(completeness);
            claim["entries"] = if present {
                serde_json::json!([{
                    "kind": kind, "key": key, "attributes": {}, "source": "src/home.ts"
                }])
            } else {
                serde_json::json!([])
            };
            set_inventory_digest(&mut claim)?;
            let bytes = serde_json::to_vec(&claim)?;
            let path = root.join("inventory.consume.json");
            fs::write(&path, &bytes)?;
            let ParseOutcome::Run(static_discovery) = parse([
                "discover",
                "--target",
                "android",
                "--adapter",
                "adapter.test",
                "--inventory",
                "inventory.consume.json",
                "--offline",
            ])?
            else {
                return Err("unexpected help".into());
            };
            let imported = super::super::discover::execute_cancellable(
                static_discovery,
                root,
                &eqm_runner::CancellationToken::default(),
            )?;
            assert_eq!(
                imported.exit_code,
                if completeness == "complete" { 0 } else { 4 }
            );
            assert!(validator.is_valid(&imported.payload.json));
            let outcome = &imported.payload.json["result"]["outcome"];
            assert_eq!(outcome["kind"], "imported");
            assert_eq!(outcome["inventory"], claim);
            let assessment = &outcome["assessment"];
            assert_eq!(assessment["status"], "unknown");
            assert_eq!(assessment["completeness"], completeness);
            assert_eq!(
                assessment["raw_digest"],
                eqm_domain::Sha256Digest::hash_content(&bytes).to_string()
            );
            let crate::cli::ParseOutcome::Run(parsed) = crate::cli::parse([
                "reconcile",
                "--target",
                "android",
                "--inventory",
                "inventory.consume.json",
                "--format",
                "json",
                "--no-progress",
            ])?
            else {
                return Err("parse".into());
            };
            let result = execute(parsed, root)?;
            assert_eq!(result.exit_code, 0);
            assert!(validator.is_valid(&result.payload.json));
            assert_eq!(result.payload.json["result"]["inventory"], *assessment);
            let facts = result.payload.json["result"]["facts"]
                .as_array()
                .ok_or("facts")?;
            let discovered = facts
                .iter()
                .filter(|fact| {
                    fact["name"]
                        .as_str()
                        .is_some_and(|name| name.ends_with(":discovered"))
                })
                .collect::<Vec<_>>();
            assert!(!discovered.is_empty());
            assert!(discovered.iter().all(|fact| fact["value"] == "unknown"
                && fact["freshness"] == "unknown"
                && fact["effective_trust"] == "untrusted_adapter_output"));
            for route in ["signup", "restore"] {
                assert!(discovered.iter().any(|fact| {
                    fact["name"]
                        .as_str()
                        .is_some_and(|name| name.ends_with(&format!(":route:{route}:discovered")))
                }));
            }
            let comparisons = result.payload.json["result"]["comparisons"]
                .as_array()
                .ok_or("comparisons")?;
            assert!(comparisons.iter().any(|comparison| {
                comparison["fact"]
                    .as_str()
                    .is_some_and(|fact| fact.ends_with(":discovered"))
                    && comparison["expected"] == "required"
                    && comparison["result"] == "unknown"
            }));
            assert_eq!(fs::read(&path)?, bytes);
            assert_eq!(fs::read(root.join("eqm.toml"))?, authored);
            assert_eq!(fs::read(root.join("eqm.lock"))?, locked);
            assert_eq!(fs::read_to_string(&binding_path)?, binding);
            assert!(!root.join(".eqm").exists());
        }

        let wrong_adapter = eqm_domain::AdapterId::new("adapter.other")?;
        assert!(
            read_inventory_claim(
                root,
                graph,
                &RepoPath::new("inventory.valid.json")?,
                &target,
                Some(&wrong_adapter),
            )
            .is_err()
        );
        assert!(
            read_inventory_claim(
                root,
                graph,
                &RepoPath::new("inventory.valid.json")?,
                &TargetId::new("ios")?,
                None,
            )
            .is_err()
        );
        assert!(
            parse([
                "discover",
                "--target",
                "android",
                "--adapter",
                "adapter.test",
                "--inventory",
                "inventory.valid.json",
                "--approve-plan",
                &adapter_digest,
            ])
            .is_err()
        );

        let mut wrong_subject = inventory;
        wrong_subject["subject"]["scope"]["target"] = serde_json::json!("ios");
        set_inventory_digest(&mut wrong_subject)?;
        let wrong_subject_path = RepoPath::new("inventory.wrong-subject.json")?;
        fs::write(
            root.join(wrong_subject_path.as_str()),
            serde_json::to_vec(&wrong_subject)?,
        )?;
        let wrong_subject = read_inventory_claim(root, graph, &wrong_subject_path, &target, None);
        assert_eq!(
            wrong_subject
                .err()
                .map(|error| error.to_string())
                .as_deref(),
            Some("inventory subject does not identify the requested target")
        );

        // The mutant differs only by a second, differently-valued `enabled`
        // member, so it must fail as an ambiguous duplicate parse at the same
        // ingress rather than as some unrelated later error.
        let duplicate_text = valid_text.replace(
            "\"enabled\":{\"type\":\"boolean\",\"value\":true}",
            "\"enabled\":{\"type\":\"boolean\",\"value\":true},\"enabled\":{\"type\":\"boolean\",\"value\":false}",
        );
        assert_ne!(
            duplicate_text, valid_text,
            "duplicate mutation did not apply"
        );
        fs::write(root.join("inventory.duplicate.json"), duplicate_text)?;
        let duplicate = read_inventory_claim(
            root,
            graph,
            &RepoPath::new("inventory.duplicate.json")?,
            &target,
            None,
        );
        assert_eq!(
            duplicate.err().map(|error| error.to_string()).as_deref(),
            Some("Json")
        );
        Ok(())
    }

    fn set_inventory_digest(inventory: &mut serde_json::Value) -> Result<(), Box<dyn Error>> {
        inventory
            .as_object_mut()
            .ok_or("inventory object")?
            .remove("inventory_digest");
        let digest =
            eqm_domain::Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&inventory)?);
        inventory["inventory_digest"] = serde_json::json!(digest.to_string());
        Ok(())
    }
}
