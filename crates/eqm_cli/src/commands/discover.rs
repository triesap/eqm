//! Static inventory inspection and explicitly approved adapter acquisition.

use super::CommandExecution;
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{PreparedSession, SessionRequest, prepare};
use eqm_application::acquisition::{DiscoveryExecutionError, execute_discovery};
use eqm_application::inventory::{locked_discovery_definition, read_inventory_claim};
use eqm_application::prepare_inventory_facts;
use eqm_application::source::inspect_development_identity;
use eqm_domain::{
    AdapterDefinition, AdapterId, Diagnostic, DiagnosticCode, InventoryCompleteness, RepoPath,
    Severity, Sha256Digest, TargetId, UtcInstant,
};
use eqm_protocol::{
    ADAPTER_REQUEST_SCHEMA, AdapterLimitsDto, AdapterOperationDto, CommandIdentity, DiagnosticDto,
    DiscoverResultV2Dto, DiscoveryOutcomeDto, EvaluationModeDto, EvidenceSubjectDto,
    InventoryAssessmentDto, InvocationContextDto, ReportEnvelope, ScopeSubjectDto,
};
use eqm_runner::{AdapterExecutionAuthority, CancellationToken, validate_inventory_response};
use std::error::Error;
use std::path::{Path, PathBuf};

/// Imports a static observation or discovers inventory under the acquisition lifecycle.
pub fn execute_cancellable(
    parsed: ParsedCli,
    start: &Path,
    cancellation: &CancellationToken,
) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let approval = option(&parsed, "--approve-plan")
        .map(str::parse::<Sha256Digest>)
        .transpose()?;
    let adapter = option(&parsed, "--adapter")
        .ok_or("adapter required")?
        .to_owned();
    let target = option(&parsed, "--target")
        .ok_or("target required")?
        .to_owned();
    let inventory_path = option(&parsed, "--inventory")
        .map(RepoPath::new)
        .transpose()?;
    let request = SessionRequest::new(parsed.global, parsed.command.name);
    let session = prepare(&request, start)?;
    if cancellation.is_cancelled() {
        return cancelled_discovery(&session, offline);
    }
    let graph = session.finalized().graph();
    let adapter_id = AdapterId::new(adapter.as_str())?;
    let target_id = TargetId::new(target.as_str())?;
    let Some(target_authority) = graph.targets().get(&target_id) else {
        return adapter_failure(
            &session,
            offline,
            format!("target `{target}` was not found"),
        );
    };
    if let Some(path) = inventory_path {
        let imported = read_inventory_claim(
            session.repository_root(),
            graph,
            &path,
            &target_id,
            Some(&adapter_id),
        )?;
        if cancellation.is_cancelled() {
            return cancelled_discovery(&session, offline);
        }
        let assessment = prepare_inventory_facts(
            Some(&imported.observation),
            Some(&imported.bytes),
            None,
            None,
            session.evaluation_time(),
            None,
        )
        .assessment_dto();
        let inventory = imported
            .observation
            .inventory()
            .cloned()
            .ok_or("missing imported inventory")?;
        return render_observation(
            &session,
            offline,
            DiscoverResultV2Dto {
                kind: CommandIdentity::Discover,
                adapter,
                target,
                outcome: DiscoveryOutcomeDto::Imported {
                    inventory: Box::new(inventory),
                    assessment,
                },
            },
            Vec::new(),
            imported.observation.completeness(),
        );
    }
    if offline {
        return adapter_failure(
            &session,
            offline,
            "native discovery cannot enforce offline execution".into(),
        );
    }
    let mut matches = graph
        .adapter_locks()
        .values()
        .filter(|lock| lock.id == adapter_id);
    let Some(lock) = matches.next().filter(|_| matches.next().is_none()) else {
        return adapter_failure(
            &session,
            offline,
            format!("adapter `{adapter}` did not resolve to exactly one committed pin"),
        );
    };
    let definition = locked_discovery_definition(lock)?;
    let target_root = session
        .repository_root()
        .join(target_authority.root().as_str());
    if eqm_manifest::confined::directory_posix_identity(&target_root).is_err() {
        return adapter_failure(
            &session,
            offline,
            format!("adapter target root for `{target}` is unavailable as an exact directory"),
        );
    }
    let request = adapter_request(&session, &definition, &target_id, &target_root)?;
    let authority = AdapterExecutionAuthority {
        executable: installed_executable(session.repository_root(), definition.digest()),
        repository_root: session.repository_root().to_path_buf(),
        cancellation: cancellation.clone(),
    };
    let response = match execute_discovery(&definition, &request, &authority, approval, offline) {
        Ok(response) => response,
        Err(DiscoveryExecutionError::ApprovalRequired(digest)) => {
            let diagnostic = adapter_diagnostic(format!(
                "adapter `{adapter}` invocation failed: {}",
                DiscoveryExecutionError::ApprovalRequired(digest)
            ))?;
            return render(
                &session,
                offline,
                Some(DiscoverResultV2Dto {
                    kind: CommandIdentity::Discover,
                    adapter,
                    target,
                    outcome: DiscoveryOutcomeDto::ApprovalRequired {
                        plan_digest: digest.to_string(),
                    },
                }),
                vec![DiagnosticDto::from_domain(&diagnostic)],
                4,
            );
        }
        Err(DiscoveryExecutionError::Adapter(eqm_runner::AdapterInvocationError::Cancelled)) => {
            return cancelled_discovery(&session, offline);
        }
        Err(error) => {
            return adapter_failure(
                &session,
                offline,
                format!("adapter `{adapter}` invocation failed: {error}"),
            );
        }
    };
    let response_diagnostics = response.diagnostics.clone();
    let observation = match validate_inventory_response(&definition, &request, response) {
        Ok(observation) => observation,
        Err(error) => {
            return adapter_failure(
                &session,
                offline,
                format!("adapter `{adapter}` inventory failed validation: {error}"),
            );
        }
    };
    let Some(inventory) = observation.inventory().cloned() else {
        return adapter_failure(
            &session,
            offline,
            format!("adapter `{adapter}` returned an error response"),
        );
    };
    if cancellation.is_cancelled() {
        return cancelled_discovery(&session, offline);
    }
    // A validated native response carries structural claims. We have neither
    // the original standalone inventory bytes nor a protected verifier here.
    let assessment = prepare_inventory_facts(
        Some(&observation),
        None,
        None,
        None,
        session.evaluation_time(),
        None,
    )
    .assessment_dto();
    let result = DiscoverResultV2Dto {
        kind: CommandIdentity::Discover,
        adapter,
        target,
        outcome: DiscoveryOutcomeDto::Executed {
            inventory: Box::new(inventory),
            assessment,
        },
    };
    render_observation(
        &session,
        offline,
        result,
        response_diagnostics,
        observation.completeness(),
    )
}

fn adapter_request(
    session: &PreparedSession,
    definition: &AdapterDefinition,
    target: &TargetId,
    target_root: &Path,
) -> Result<eqm_protocol::AdapterRequestDto, Box<dyn Error>> {
    adapter_request_with_random(session, definition, target, target_root, |bytes| {
        getrandom::fill(bytes).map_err(|_| "secure random source unavailable")
    })
}

fn adapter_request_with_random(
    session: &PreparedSession,
    definition: &AdapterDefinition,
    target: &TargetId,
    target_root: &Path,
    random: impl FnOnce(&mut [u8]) -> Result<(), &'static str>,
) -> Result<eqm_protocol::AdapterRequestDto, Box<dyn Error>> {
    let git = Path::new("/usr/bin/git").canonicalize()?;
    let (repository, source_commit) =
        inspect_development_identity(session.repository_root(), &git)?;
    let request_id = invocation_request_id(random)?;
    let limits = definition.limits();
    Ok(eqm_protocol::AdapterRequestDto {
        schema: ADAPTER_REQUEST_SCHEMA.to_string(),
        request_id,
        adapter: definition.id().as_str().to_owned(),
        adapter_digest: definition.digest().to_string(),
        operation: AdapterOperationDto::Discover,
        subject: EvidenceSubjectDto {
            repository: repository.as_str().to_owned(),
            repository_id_digest: Sha256Digest::hash_content(repository.as_str().as_bytes())
                .to_string(),
            scope: ScopeSubjectDto::Target {
                target: target.as_str().to_owned(),
            },
            source_commit: source_commit.as_str().to_owned(),
            build_id: None,
            artifact_digest: None,
            target_configuration_digest: session.workspace_digest().to_string(),
        },
        target: target.as_str().to_owned(),
        target_root: target_root.to_string_lossy().into_owned(),
        limits: AdapterLimitsDto {
            timeout_ms: limits.timeout().get(),
            max_input_bytes: limits.max_input_bytes().get(),
            max_output_bytes: limits.max_output_bytes().get(),
            max_entries: limits.max_entries().get(),
            max_depth: limits.max_depth().get(),
        },
    })
}

fn invocation_request_id(
    random: impl FnOnce(&mut [u8]) -> Result<(), &'static str>,
) -> Result<String, Box<dyn Error>> {
    let mut request_random = [0_u8; 16];
    random(&mut request_random)?;
    let random_hex = request_random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!("discover-{random_hex}"))
}

fn installed_executable(root: &Path, digest: Sha256Digest) -> PathBuf {
    root.join(".eqm")
        .join("adapters")
        .join(digest.to_string().trim_start_matches("sha256:"))
}

fn adapter_failure(
    session: &PreparedSession,
    offline: bool,
    message: String,
) -> Result<CommandExecution, Box<dyn Error>> {
    let diagnostic = adapter_diagnostic(message)?;
    render(
        session,
        offline,
        None,
        vec![DiagnosticDto::from_domain(&diagnostic)],
        4,
    )
}

fn cancelled_discovery(
    session: &PreparedSession,
    offline: bool,
) -> Result<CommandExecution, Box<dyn Error>> {
    render(
        session,
        offline,
        None,
        vec![DiagnosticDto::from_domain(&super::acquisition_cancelled()?)],
        super::ACQUISITION_CANCELLED_EXIT,
    )
}

fn adapter_diagnostic(message: String) -> Result<Diagnostic, Box<dyn Error>> {
    Ok(Diagnostic::new(
        DiagnosticCode::from_number(700).ok_or("diagnostic code")?,
        Severity::Error,
        message,
        None,
        Vec::new(),
        Some("Install the exact committed adapter pin locally or correct its response.".into()),
    )?)
}

fn render_observation(
    session: &PreparedSession,
    offline: bool,
    result: DiscoverResultV2Dto,
    mut diagnostics: Vec<DiagnosticDto>,
    completeness: InventoryCompleteness,
) -> Result<CommandExecution, Box<dyn Error>> {
    let complete = completeness == InventoryCompleteness::Complete;
    if !complete {
        diagnostics.push(DiagnosticDto::from_domain(&adapter_diagnostic(format!(
            "adapter `{}` claimed {completeness} inventory",
            result.adapter
        ))?));
    }
    diagnostics.sort_unstable();
    render(
        session,
        offline,
        Some(result),
        diagnostics,
        if complete { 0 } else { 4 },
    )
}

fn render(
    session: &PreparedSession,
    offline: bool,
    result: Option<DiscoverResultV2Dto>,
    diagnostics: Vec<DiagnosticDto>,
    exit_code: u8,
) -> Result<CommandExecution, Box<dyn Error>> {
    let human = match result.as_ref().map(|result| &result.outcome) {
        Some(DiscoveryOutcomeDto::ApprovalRequired { plan_digest }) => {
            format!("executable discovery requires approval of plan {plan_digest}")
        }
        Some(DiscoveryOutcomeDto::Executed { assessment, .. }) => {
            format!(
                "adapter discovery recorded an observation with {} eligibility",
                eligibility(assessment)
            )
        }
        Some(DiscoveryOutcomeDto::Imported { assessment, .. }) => {
            format!(
                "static discovery read an observation with {} eligibility",
                eligibility(assessment)
            )
        }
        None if exit_code == super::ACQUISITION_CANCELLED_EXIT => {
            "adapter discovery cancelled".into()
        }
        None => "adapter discovery failed".into(),
    };
    let envelope = ReportEnvelope::new(
        CommandIdentity::Discover,
        Some(session.workspace_digest()),
        context(offline, session.evaluation_time())?,
        result,
        diagnostics,
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human,
            json: serde_json::from_slice(
                &envelope.to_public_json(eqm_protocol::MAX_REPORT_JSON_BYTES)?,
            )?,
            sarif: None,
            markdown: None,
        },
        exit_code,
    })
}

const fn eligibility(assessment: &InventoryAssessmentDto) -> &'static str {
    match assessment {
        InventoryAssessmentDto::Unknown { .. } => "unknown",
        InventoryAssessmentDto::CurrentVerified { .. } => "current verified",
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

#[cfg(all(
    test,
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )
))]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::cli::{ParseOutcome, parse};
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
        execute_cancellable(parsed, start, &CancellationToken::default())
    }

    #[test]
    fn invocation_id_uses_all_injected_128_random_bits() -> Result<(), Box<dyn Error>> {
        let request_id = invocation_request_id(|bytes| {
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = u8::try_from(index).map_err(|_| "test byte overflow")?;
            }
            Ok(())
        })?;
        assert_eq!(request_id, "discover-000102030405060708090a0b0c0d0e0f");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn fake_adapter_is_invoked_only_through_its_exact_local_pin() -> Result<(), Box<dyn Error>> {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/android-ios");
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::copy(source.join("eqm.toml"), root.join("eqm.toml"))?;
        copy_tree(&source.join("eqm"), &root.join("eqm"))?;
        fs::create_dir_all(root.join("apps/android"))?;
        git(root, &["init", "-q"])?;
        git(
            root,
            &[
                "remote",
                "add",
                "origin",
                "git@github.com:example/project.git",
            ],
        )?;
        git(root, &["add", "."])?;
        git(
            root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        )?;
        let lock_path = root.join("eqm.lock");
        let script = br#"#!/bin/sh
IFS= read -r request || [ -n "$request" ] || exit 8
nonce=${request#*\"request_id\":\"}
nonce=${nonce%%\"*}
printf ran > adapter-marker
printf '{"request_id":"%s",' "$nonce"
/bin/cat response-body.json
"#;
        let digest = Sha256Digest::hash_content(script);
        let executable = installed_executable(root, digest);
        fs::create_dir_all(executable.parent().ok_or("adapter parent")?)?;
        fs::write(&executable, script)?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        let lock = format!(
            "schema = \"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/lock.schema.json\"\nversion = 1\n\n[[adapters]]\nid = \"adapter.test\"\nversion = \"1.0.0\"\nsource = \"https://example.com/adapters/test\"\nresolved = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\ndigest = \"{digest}\"\nprotocol = 1\n"
        );
        fs::write(&lock_path, lock)?;
        let session = prepare(
            &SessionRequest::new(Default::default(), crate::cli::CommandName::Discover),
            root,
        )?;
        let graph = session.finalized().graph();
        let definition = locked_discovery_definition(
            graph
                .adapter_locks()
                .values()
                .next()
                .ok_or("fixture lock")?,
        )?;
        let target = TargetId::new("android")?;
        let target_root = root.join("apps/android").canonicalize()?;
        let request = adapter_request(&session, &definition, &target, &target_root)?;
        let mut inventory = serde_json::json!({
            "schema": eqm_protocol::INVENTORY_SCHEMA.to_string(),
            "adapter": request.adapter,
            "adapter_digest": request.adapter_digest,
            "target": request.target,
            "subject": request.subject,
            "generated_at": "2026-08-07T12:00:00Z",
            "completeness": "complete",
            "entries": [],
            "diagnostics": []
        });
        inventory["inventory_digest"] = serde_json::json!(
            Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&inventory)?).to_string()
        );
        let response = serde_json::to_string(&serde_json::json!({
            "schema": eqm_protocol::ADAPTER_RESPONSE_SCHEMA.to_string(),
            "adapter": inventory["adapter"],
            "adapter_digest": inventory["adapter_digest"],
            "status": "ok",
            "inventory": inventory,
            "diagnostics": []
        }))?;
        fs::write(
            target_root.join("response-body.json"),
            response.strip_prefix('{').ok_or("response object")?,
        )?;
        let validator = jsonschema::draft202012::new(&eqm_protocol::command_result_schema_v2()?)?;
        (|| {
            let ParseOutcome::Run(parsed) = parse([
                "discover",
                "--adapter",
                "adapter.test",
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
            assert_eq!(execution.exit_code, 4);
            assert_eq!(
                execution.payload.json["diagnostics"][0]["code"],
                "EQM-E0700"
            );
            let outcome = &execution.payload.json["result"]["outcome"];
            assert_eq!(outcome["kind"], "approval_required");
            assert!(validator.is_valid(&execution.payload.json));
            let marker = root.join("apps/android/adapter-marker");
            assert!(!marker.exists());
            let digest = outcome["plan_digest"].as_str().ok_or("approval digest")?;
            let stale_digest = Sha256Digest::hash_content(b"stale approval").to_string();
            let ParseOutcome::Run(stale) = parse([
                "discover",
                "--adapter",
                "adapter.test",
                "--target",
                "android",
                "--approve-plan",
                &stale_digest,
            ])?
            else {
                return Err("unexpected help".into());
            };
            let stale = execute(stale, root)?;
            assert_eq!(stale.exit_code, 4);
            assert_eq!(stale.payload.json["result"]["outcome"], *outcome);
            assert!(!marker.exists());
            let ParseOutcome::Run(approved) = parse([
                "discover",
                "--adapter",
                "adapter.test",
                "--target",
                "android",
                "--approve-plan",
                digest,
            ])?
            else {
                return Err("unexpected help".into());
            };
            let approved = execute(approved, root)?;
            assert_eq!(approved.exit_code, 0, "{}", approved.payload.json);
            assert!(validator.is_valid(&approved.payload.json));
            let observed = &approved.payload.json["result"]["outcome"];
            assert_eq!(observed["kind"], "executed");
            assert_eq!(observed["inventory"], inventory);
            assert_eq!(observed["assessment"]["status"], "unknown");
            assert_eq!(observed["assessment"]["completeness"], "complete");
            assert!(observed["assessment"].get("raw_digest").is_none());
            let mut invalid = approved.payload.json.clone();
            invalid["result"]["outcome"]["inventory"] = serde_json::json!({});
            assert!(!validator.is_valid(&invalid));
            let mut invalid = approved.payload.json.clone();
            invalid["result"]["outcome"]["assessment"]["status"] =
                serde_json::json!("current_verified");
            assert!(!validator.is_valid(&invalid));
            invalid["result"]["outcome"]["assessment"]["raw_digest"] =
                inventory["inventory_digest"].clone();
            assert!(
                !validator.is_valid(&invalid),
                "rejected reasons imply Unknown"
            );
            invalid["result"]["outcome"]["assessment"]
                .as_object_mut()
                .ok_or("assessment object")?
                .remove("reasons");
            assert!(validator.is_valid(&invalid));
            assert_eq!(fs::read_to_string(&marker)?, "ran");
            fs::remove_file(&marker)?;
            let ParseOutcome::Run(offline) = parse([
                "discover",
                "--adapter",
                "adapter.test",
                "--target",
                "android",
                "--approve-plan",
                digest,
                "--offline",
            ])?
            else {
                return Err("unexpected help".into());
            };
            let offline = execute(offline, root)?;
            assert_eq!(offline.exit_code, 4);
            assert!(!marker.exists());
            fs::write(&executable, b"#!/bin/sh\nexit 0\n")?;
            let ParseOutcome::Run(parsed) = parse([
                "discover",
                "--adapter",
                "adapter.test",
                "--target",
                "android",
                "--approve-plan",
                digest,
            ])?
            else {
                return Err("unexpected help".into());
            };
            let mismatch = execute(parsed, root)?;
            assert_eq!(mismatch.exit_code, 4);
            assert!(
                mismatch.payload.json["diagnostics"][0]["message"]
                    .as_str()
                    .ok_or("pin diagnostic")?
                    .contains("PinMismatch")
            );
            let alias_destination = root.join("apps/other");
            fs::rename(root.join("apps/android"), &alias_destination)?;
            std::os::unix::fs::symlink(&alias_destination, root.join("apps/android"))?;
            let ParseOutcome::Run(aliased) = parse([
                "discover",
                "--adapter",
                "adapter.test",
                "--target",
                "android",
            ])?
            else {
                return Err("unexpected help".into());
            };
            let aliased = execute(aliased, root)?;
            assert_eq!(aliased.exit_code, 4);
            assert!(aliased.payload.json.get("result").is_none());
            assert!(
                aliased.payload.json["diagnostics"][0]["message"]
                    .as_str()
                    .ok_or("aliased directory diagnostic")?
                    .contains("unavailable as an exact directory")
            );
            assert!(!alias_destination.join("adapter-marker").exists());
            Ok::<_, Box<dyn Error>>(())
        })()
    }

    #[cfg(unix)]
    fn copy_tree(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let target = destination.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_tree(&entry.path(), &target)?;
            } else {
                fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn git(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
        if Command::new("git")
            .args(arguments)
            .current_dir(root)
            .status()?
            .success()
        {
            Ok(())
        } else {
            Err("Git fixture command failed".into())
        }
    }
}
