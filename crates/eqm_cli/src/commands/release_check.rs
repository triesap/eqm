//! Exact release-subject gate over immutable records and prepared evidence.

#[cfg(test)]
use super::attest;
use super::{CommandExecution, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{PreparedSession, SessionRequest, prepare};
use eqm_application::AuthorityError;
#[cfg(test)]
use eqm_application::evaluation::local_acquisition_profiles;
use eqm_application::release::prepare_release_candidate;
use eqm_domain::{
    Diagnostic, DiagnosticCode, ReleaseRecord, RepoPath, Severity, TargetId, UnitId, UtcInstant,
};
#[cfg(test)]
use eqm_domain::{
    DurationMillis, EvidenceScopeSubject, EvidenceSubject, SelectorText, Sha256Digest, TrustLevel,
};
#[cfg(test)]
use eqm_engine::{FacetStatus, ScopeSubject, VerificationBinding, VerificationObject};
use eqm_engine::{ReleaseCheck, ReleaseGateStatus, TargetConformance};
use eqm_protocol::{
    CommandIdentity, EvaluationModeDto, InvocationContextDto, ReleaseCheckResultDto,
    ReleaseRecordDto, ReportEnvelope,
};
#[cfg(test)]
use eqm_protocol::{EvidencePayloadDto, EvidenceResultDto};
#[cfg(test)]
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::Path;
#[cfg(test)]
use std::process::Command;

/// Evaluates one exact release record against current policy and prepared evidence.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    let now = eqm_application::clock::host_evaluation_time()?;
    execute_with_authority(parsed, start, now, &UnconfiguredTrust)
}

fn execute_with_authority(
    parsed: ParsedCli,
    start: &Path,
    now: UtcInstant,
    authority: &impl ReleaseTrustAuthority,
) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let profiles = parsed.global.profiles.clone();
    let scenarios = parsed.global.scenarios.clone();
    let policy = parsed.global.policy.clone();
    let record_path = option(&parsed, "--release-record")
        .ok_or("release record required")?
        .to_owned();
    let request = SessionRequest::at(parsed.global, parsed.command.name, now);
    let session = prepare(&request, start)?;
    let input = evaluation::release_selection_request(policy.as_deref(), &profiles, &scenarios)?;
    let assessed = assess_release(&session, &input, &record_path, authority)?;
    release_execution(&session, assessed, now, offline)
}

pub(super) struct ReleaseAssessment {
    record: ReleaseRecordDto,
    subject: ReleaseRecord,
    scope: Option<eqm_application::PreparedObligationIdentities>,
    outcome: ReleaseOutcome,
}

struct ReleaseOutcome {
    status: ReleaseGateStatus,
    conformance: Option<TargetConformance>,
    exposure: &'static str,
    waivers: BTreeSet<eqm_domain::WaiverId>,
    runtime: BTreeMap<UnitId, ReleaseCheck>,
    exposure_diagnostics: ExposureDiagnostics,
    unavailability: Option<&'static str>,
}

#[derive(Default)]
struct ExposureDiagnostics {
    groups: BTreeMap<Option<UnitId>, ExposureDiagnosticGroup>,
    all_codes: BTreeSet<DiagnosticCode>,
}

#[derive(Default)]
struct ExposureDiagnosticGroup {
    findings: Vec<Diagnostic>,
    codes: BTreeSet<DiagnosticCode>,
}

impl ExposureDiagnostics {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    fn insert(&mut self, unit: Option<UnitId>, finding: Diagnostic) {
        let group = self.groups.entry(unit).or_default();
        group.codes.insert(finding.code());
        self.all_codes.insert(finding.code());
        group.findings.push(finding);
    }

    fn all(&self) -> impl Iterator<Item = &Diagnostic> {
        self.groups.values().flat_map(|group| &group.findings)
    }

    fn extend_codes(&self, row: &eqm_engine::MatrixAxisKey, codes: &mut BTreeSet<DiagnosticCode>) {
        match row {
            eqm_engine::MatrixAxisKey::ReleaseGate => codes.extend(&self.all_codes),
            eqm_engine::MatrixAxisKey::Unit(unit) => {
                for key in [None, Some(unit.clone())] {
                    if let Some(group) = self.groups.get(&key) {
                        codes.extend(&group.codes);
                    }
                }
            }
            _ => {}
        }
    }
}

impl ReleaseAssessment {
    fn unavailable(
        candidate: eqm_application::release::PreparedReleaseCandidate<'_>,
        scope: Option<eqm_application::PreparedObligationIdentities>,
        exposure: &'static str,
        reason: &'static str,
    ) -> Self {
        let (record, subject, _) = candidate.into_record();
        Self {
            record,
            subject,
            scope,
            outcome: ReleaseOutcome {
                status: ReleaseGateStatus::Unknown,
                conformance: None,
                exposure,
                waivers: BTreeSet::new(),
                runtime: BTreeMap::new(),
                exposure_diagnostics: ExposureDiagnostics::default(),
                unavailability: Some(reason),
            },
        }
    }

    pub(super) fn describes_column(&self, column: &eqm_engine::MatrixAxisKey) -> bool {
        matches!(column, eqm_engine::MatrixAxisKey::Target(target) if target == self.subject.target())
    }

    pub(super) fn unavailable_reason(&self) -> &'static str {
        self.outcome
            .unavailability
            .unwrap_or("The exact release assessment lacks required verified input for this cell.")
    }

    pub(super) fn matrix_exposure_diagnostics(
        &self,
        matrix: &eqm_engine::Matrix,
    ) -> Result<Vec<Diagnostic>, Box<dyn Error>> {
        let rows: BTreeSet<_> = matrix
            .cells
            .iter()
            .filter(|cell| self.describes_column(&cell.column))
            .map(|cell| &cell.row)
            .collect();
        let diagnostics = &self.outcome.exposure_diagnostics;
        if rows.contains(&eqm_engine::MatrixAxisKey::ReleaseGate) {
            return limit_exposure_diagnostics(diagnostics.all());
        }
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let units = rows.into_iter().filter_map(|row| match row {
            eqm_engine::MatrixAxisKey::Unit(unit) => Some(Some(unit.clone())),
            _ => None,
        });
        let groups = std::iter::once(None)
            .chain(units)
            .filter_map(|key| diagnostics.groups.get(&key));
        limit_exposure_diagnostics(groups.flat_map(|group| &group.findings))
    }

    pub(super) fn protected_projection(
        &self,
    ) -> Option<(
        &eqm_engine::RequiredUniverse,
        &eqm_application::PreparedObligationIdentities,
    )> {
        let scope = self.scope.as_ref()?;
        Some((scope.universe(), scope))
    }
}

pub(super) fn project_release_assessment(
    kind: eqm_engine::MatrixKind,
    universe: &eqm_engine::RequiredUniverse,
    assessment: Option<&ReleaseAssessment>,
    unit: Option<&eqm_domain::UnitId>,
    target: Option<&TargetId>,
) -> Result<eqm_engine::Matrix, eqm_engine::MatrixError> {
    use eqm_engine::{AuthorityOrigin, EvaluationMode, MatrixAxisKey, MatrixError, MatrixStatus};

    let exact = assessment.and_then(|assessment| {
        assessment
            .protected_projection()
            .map(|(scope, _)| (assessment, scope))
    });
    if exact.is_some_and(|(assessment, scope)| {
        scope.mode() != EvaluationMode::Release
            || scope.authority_origin() != AuthorityOrigin::ProtectedBaseline
            || scope.release_context() != Some(assessment.subject.record_digest())
            || !scope
                .policy()
                .required_targets()
                .contains(assessment.subject.target())
            || assessment.record.target != assessment.subject.target().as_str()
    }) {
        return Err(MatrixError::ForeignAssessmentContext);
    }
    let mut matrix = eqm_engine::prepare_release_matrix(
        kind,
        exact.map_or(universe, |(_, scope)| scope),
        unit,
        target,
    )?;
    if let Some(assessment) = assessment {
        for column in &mut matrix.columns {
            if assessment.describes_column(&column.key) {
                column.label = format!("{} ({})", column.label, assessment.subject.record_digest())
                    .into_boxed_str();
            }
        }
    }
    if let Some((assessment, _)) = exact {
        for cell in &mut matrix.cells {
            if !assessment.describes_column(&cell.column) {
                continue;
            }
            cell.value.status = match &cell.row {
                MatrixAxisKey::ReleaseGate => match assessment.outcome.status {
                    ReleaseGateStatus::Pass => MatrixStatus::Pass,
                    ReleaseGateStatus::Conditional => MatrixStatus::Conditional,
                    ReleaseGateStatus::Fail => MatrixStatus::Fail,
                    ReleaseGateStatus::Unknown => MatrixStatus::Unknown,
                },
                MatrixAxisKey::Unit(unit) => match assessment.outcome.runtime.get(unit) {
                    Some(ReleaseCheck::Match) => MatrixStatus::Pass,
                    Some(ReleaseCheck::Waived) => MatrixStatus::Conditional,
                    Some(ReleaseCheck::Mismatch) => MatrixStatus::Fail,
                    Some(ReleaseCheck::Unknown) | None => MatrixStatus::Unknown,
                },
                _ => return Err(MatrixError::UnsupportedResolutionKind),
            };
            assessment
                .outcome
                .exposure_diagnostics
                .extend_codes(&cell.row, &mut cell.value.diagnostics);
        }
    }
    Ok(matrix)
}

pub(super) fn assess_release(
    session: &PreparedSession,
    input: &eqm_application::PolicySelectionRequest,
    record_path: &str,
    authority: &impl ReleaseTrustAuthority,
) -> Result<ReleaseAssessment, Box<dyn Error>> {
    let candidate = prepare_release_candidate(session, &RepoPath::new(record_path)?)?;
    let prepared = match candidate.prepare_authority(input, authority.graph_provider()) {
        Ok(prepared) => prepared,
        Err(eqm_application::ProtectedPreparationError::Authority(
            AuthorityError::MissingProvider
            | AuthorityError::Unavailable
            | AuthorityError::EvaluatorUnavailable,
        )) => {
            return Ok(ReleaseAssessment::unavailable(
                candidate,
                None,
                "protected_authority:unknown",
                "Independent protected release authority is unavailable.",
            ));
        }
        Err(error) => return Err(error.into()),
    };
    let frozen =
        eqm_application::prepare_expected_selections(session.finalized(), &prepared, None)?;
    let identities = eqm_application::prepare_obligation_identities(session.finalized(), &frozen)?;

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        if let Some(snapshot) = authority.evaluate_snapshot(&candidate, &prepared, &identities)? {
            let assessed = candidate.evaluate_gate(&prepared, &identities, &snapshot)?;
            let (record_dto, record, _) = candidate.into_record();
            let outcome = project_gate(assessed)?;
            return Ok(ReleaseAssessment {
                record: record_dto,
                subject: record,
                scope: Some(identities),
                outcome,
            });
        }
    }

    // A prepared release still requires a confined source inspection when
    // its typed evidence snapshot is unavailable.
    candidate.source_subject()?;
    Ok(ReleaseAssessment::unavailable(
        candidate,
        Some(identities),
        "runtime_facts:unknown",
        "The complete independently prepared release snapshot is unavailable.",
    ))
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn project_gate(
    assessment: eqm_application::release::ReleaseGateAssessment,
) -> Result<ReleaseOutcome, Box<dyn Error>> {
    let unavailability = assessment
        .exposure
        .findings()
        .iter()
        .find(|finding| !finding.reason.is_mismatch())
        .map(|finding| finding.reason.message());
    let runtime = assessment.exposure.unit_statuses().clone();
    let exposure_diagnostics = exposure_diagnostics(assessment.exposure.findings())?;
    Ok(ReleaseOutcome {
        conformance: Some(assessment.conformance),
        status: assessment.status,
        exposure: match assessment.exposure.status() {
            ReleaseCheck::Match => "runtime_facts:match",
            ReleaseCheck::Mismatch => "runtime_facts:mismatch",
            ReleaseCheck::Unknown | ReleaseCheck::Waived => "runtime_facts:unknown",
        },
        waivers: assessment.waivers,
        runtime,
        exposure_diagnostics,
        unavailability,
    })
}

fn release_execution(
    session: &PreparedSession,
    assessed: ReleaseAssessment,
    now: UtcInstant,
    offline: bool,
) -> Result<CommandExecution, Box<dyn Error>> {
    let ReleaseOutcome {
        status,
        conformance,
        exposure,
        waivers,
        exposure_diagnostics,
        ..
    } = assessed.outcome;
    let result = ReleaseCheckResultDto {
        kind: CommandIdentity::ReleaseCheck,
        subject: assessed.record,
        status: gate(status).to_owned(),
        conformance: conformance.map_or("unknown", target_conformance).to_owned(),
        equivalence: "unknown".to_owned(),
        exposure: BTreeSet::from([exposure.to_owned()]),
        waivers: waivers.into_iter().map(|id| id.to_string()).collect(),
    };
    let envelope = ReportEnvelope::new(
        CommandIdentity::ReleaseCheck,
        Some(session.workspace_digest()),
        context(offline, now)?,
        Some(result),
        limit_exposure_diagnostics(exposure_diagnostics.all())?
            .iter()
            .map(eqm_protocol::DiagnosticDto::from_domain)
            .collect(),
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human: format!("release gate: {} (shadow assessment)", gate(status)),
            json: serde_json::from_slice(
                &envelope.to_public_json(eqm_protocol::MAX_REPORT_JSON_BYTES)?,
            )?,
            sarif: None,
            markdown: None,
        },
        exit_code: match status {
            ReleaseGateStatus::Pass => 0,
            ReleaseGateStatus::Conditional | ReleaseGateStatus::Fail => 1,
            ReleaseGateStatus::Unknown => 7,
        },
    })
}

pub(super) trait ReleaseTrustAuthority {
    fn graph_provider(&self) -> Option<&dyn eqm_application::AuthorityProvider> {
        None
    }
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    fn evaluate_snapshot(
        &self,
        _candidate: &eqm_application::release::PreparedReleaseCandidate<'_>,
        _prepared: &eqm_application::PreparedObligations<'_>,
        _identities: &eqm_application::PreparedObligationIdentities,
    ) -> Result<Option<eqm_application::release::ReleaseSnapshot>, Box<dyn Error>> {
        Ok(None)
    }
}

pub(super) struct UnconfiguredTrust;

impl ReleaseTrustAuthority for UnconfiguredTrust {}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn exposure_diagnostics(
    findings: &[eqm_application::release::ReleaseExposureFinding],
) -> Result<ExposureDiagnostics, Box<dyn Error>> {
    let unknown = DiagnosticCode::from_number(502).ok_or("diagnostic code")?;
    let mismatch = DiagnosticCode::from_number(503).ok_or("diagnostic code")?;
    let mut diagnostics = ExposureDiagnostics::default();
    for finding in findings {
        let (code, severity) = if finding.reason.is_mismatch() {
            (mismatch, Severity::Error)
        } else {
            (unknown, Severity::Warning)
        };
        let reason = finding.reason.message();
        let message = finding.coordinate.as_ref().map_or_else(
            || reason.to_owned(),
            |coordinate| match &coordinate.route {
                Some(route) => format!(
                    "Exposure for {} on {} at {}. {reason}",
                    coordinate.unit,
                    coordinate.surface,
                    route.as_str(),
                ),
                None => format!(
                    "Exposure for {} on {}. {reason}",
                    coordinate.unit, coordinate.surface,
                ),
            },
        );
        diagnostics.insert(
            finding
                .coordinate
                .as_ref()
                .map(|coordinate| coordinate.unit.clone()),
            Diagnostic::new(code, severity, message, None, Vec::new(), None)?,
        );
    }
    Ok(diagnostics)
}

fn limit_exposure_diagnostics<'a>(
    mut findings: impl Iterator<Item = &'a Diagnostic>,
) -> Result<Vec<Diagnostic>, Box<dyn Error>> {
    const MAX_FINDINGS: usize = 64;
    let mut diagnostics: Vec<_> = findings.by_ref().take(MAX_FINDINGS).cloned().collect();
    let mut omitted = BTreeMap::new();
    for finding in findings {
        let (count, _) = omitted
            .entry(finding.code())
            .or_insert((0, finding.severity()));
        *count += 1;
    }
    for (code, (count, severity)) in omitted {
        diagnostics.push(Diagnostic::new(
            code,
            severity,
            format!("{count} additional {code} exposure findings exceeded the reporting limit."),
            None,
            Vec::new(),
            None,
        )?);
    }
    Ok(diagnostics)
}

#[cfg(test)]
fn evidence_coordinate_matches(
    session: &PreparedSession,
    key: &eqm_engine::ObligationKey,
    evidence: &EvidenceResultDto,
    record: &ReleaseRecordDto,
    profile_values: &[eqm_protocol::ProfileValueDto],
) -> bool {
    // RF79: an ordinary per-target evidence result can only satisfy the exact
    // target coordinate it was produced for. Provider and TargetSet (scenario/
    // end-to-end) scope requires complete exact subject, configuration,
    // participant and dependency authority; until that representation is
    // integrated by its owning later step these coordinates must fail closed
    // rather than accept an unrestricted-provider or any-member-target-set
    // shortcut. They stay visible as Missing/Unknown and can never produce
    // Pass or Conditional.
    let ScopeSubject::Target(target) = &key.subject else {
        return false;
    };
    if evidence.target != target.as_str()
        || evidence.unit != key.unit.as_str()
        || !evidence.requirements.contains(key.requirement.as_str())
        || !evidence.facets.contains(&key.facet.to_string())
    {
        return false;
    }
    let matching = session
        .finalized()
        .graph()
        .bindings()
        .values()
        .filter(|binding| binding.target() == target && binding.unit().as_str() == evidence.unit)
        .flat_map(|binding| {
            binding
                .evidence()
                .values()
                .filter(move |specification| {
                    specification.requirements().contains(&key.requirement)
                        && specification.facets().contains(&key.facet)
                        && specification.kind().to_string() == evidence.kind
                })
                .map(move |specification| {
                    Sha256Digest::hash_content(
                        format!("{}:{}", binding.id(), specification.id()).as_bytes(),
                    )
                })
        })
        .collect::<Vec<_>>();
    matching.len() == 1
        && evidence.evidence_spec_digest == matching[0].to_string()
        && evidence.binding_digest == matching[0].to_string()
        && evidence.contract_digest == session.workspace_digest().to_string()
        && evidence.policy_digest == session.workspace_digest().to_string()
        && evidence.profile_values == profile_values
        && evidence.release_record_digest.as_deref() == Some(record.record_digest.as_str())
}

#[cfg(test)]
fn repository_identity(root: &Path) -> Result<String, Box<dyn Error>> {
    Ok(eqm_application::source::repository_identity(root)?
        .as_str()
        .to_owned())
}

#[cfg(test)]
fn git_output(root: &Path, arguments: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(root)
        .output()?;
    if !output.status.success() {
        return Err("Git identity acquisition failed".into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn gate(value: ReleaseGateStatus) -> &'static str {
    match value {
        ReleaseGateStatus::Pass => "pass",
        ReleaseGateStatus::Conditional => "conditional",
        ReleaseGateStatus::Fail => "fail",
        ReleaseGateStatus::Unknown => "unknown",
    }
}

const fn target_conformance(value: TargetConformance) -> &'static str {
    match value {
        TargetConformance::Conformant => "conformant",
        TargetConformance::ConditionallyConformant => "conditionally_conformant",
        TargetConformance::Nonconformant => "nonconformant",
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

fn context(offline: bool, at: UtcInstant) -> Result<InvocationContextDto<(), ()>, Box<dyn Error>> {
    Ok(InvocationContextDto::new(
        EvaluationModeDto::Release,
        Vec::new(),
        None,
        None,
        offline,
        at,
    )?)
}

#[cfg(test)]
#[path = "../../../eqm_application/tests/support/configured_baseline.rs"]
mod configured_baseline;

#[cfg(test)]
pub(crate) mod tests {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    mod scope_controls;

    use super::*;
    use crate::cli::{ParseOutcome, parse};
    use eqm_protocol::{FactValueDto, RuntimeFactDto, RuntimeFactsDto};
    use serde_json::json;
    use std::fs;

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    mod snapshot_fixture;

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    mod lifecycle_fixture;

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    mod verified_subject_controls;

    #[test]
    fn release_context_preserves_injected_subsecond_instant() -> Result<(), Box<dyn Error>> {
        let at: UtcInstant = "2026-01-02T03:04:05.000000123Z".parse()?;
        let value = serde_json::to_value(context(false, at)?)?;
        assert_eq!(value["evaluated_at"], "2026-01-02T03:04:05.000000123Z");
        Ok(())
    }

    #[test]
    fn release_command_uses_the_injected_instant() -> Result<(), Box<dyn Error>> {
        // S011/RF09: the actual release check command carries the injected
        // subsecond instant through to its result envelope, not only a helper.
        let repository = release_fixture("pass", false, "signed_ci")?;
        let at: UtcInstant = "2026-08-08T12:00:00.000000123Z".parse()?;
        let execution = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            at,
            &synthetic_release_authority(repository.path())?,
        )?;
        assert_eq!(
            execution.payload.json["context"]["evaluated_at"],
            "2026-08-08T12:00:00.000000123Z"
        );
        Ok(())
    }

    #[test]
    fn overly_nested_workspace_cannot_prepare_a_release_decision() -> Result<(), Box<dyn Error>> {
        let fixture = crate::test_support::example_repository()?;
        let depth = eqm_manifest::confined::WorkspaceWalkLimits::default().depth;
        let mut nested = fixture.path().to_path_buf();
        for _ in 0..=depth {
            nested.push("n");
        }
        std::fs::create_dir_all(nested)?;
        let crate::cli::ParseOutcome::Run(parsed) = crate::cli::parse([
            "release",
            "check",
            "--release-record",
            "fixture.json",
            "--config",
            "eqm.toml",
        ])?
        else {
            return Err("unexpected help".into());
        };
        let error = execute(parsed, fixture.path())
            .err()
            .ok_or("over-depth workspace admitted a release decision")?;
        assert!(matches!(
            error.downcast_ref::<crate::session::SessionError>(),
            Some(crate::session::SessionError::Load(
                eqm_manifest::LoadError::Discovery(eqm_manifest::DiscoveryError::DepthLimit)
            ))
        ));
        Ok(())
    }

    #[test]
    fn release_record_ingress_honors_the_established_bound() -> Result<(), Box<dyn Error>> {
        // RF07: a valid record padded with JSON whitespace behaves as specified
        // immediately below, at and above the 16 MiB release-record bound.
        const LIMIT: usize = 16 * 1024 * 1024;
        let repository = release_fixture("pass", false, "signed_ci")?;
        let root = repository.path();
        let request =
            SessionRequest::new(Default::default(), crate::cli::CommandName::ReleaseCheck);
        let session = prepare(&request, root)?;
        let relative = ".eqm/releases/pass.generated.json";
        let path = root.join(relative);
        let base = fs::read(&path)?;
        for (size, expected_ok) in [(LIMIT - 1, true), (LIMIT, true), (LIMIT + 1, false)] {
            let mut padded = base.clone();
            padded.resize(size, b' ');
            fs::write(&path, &padded)?;
            assert_eq!(
                prepare_release_candidate(&session, &RepoPath::new(relative)?).is_ok(),
                expected_ok,
                "release record of {size} bytes"
            );
        }
        Ok(())
    }

    struct FixtureVerifier(
        eqm_application::authority::AuthorityProgram,
        std::cell::RefCell<Option<eqm_application::AdapterVerification>>,
        std::cell::Cell<Option<(Sha256Digest, UtcInstant)>>,
        std::cell::RefCell<Option<sigstore_verify::crypto::VerificationKey>>,
    );

    impl eqm_application::EvidenceVerifier for FixtureVerifier {
        fn program(&self) -> &eqm_application::authority::AuthorityProgram {
            &self.0
        }

        fn verify(
            &self,
            request: &eqm_application::VerificationRequest<'_>,
        ) -> Result<eqm_application::AdapterVerification, eqm_application::VerificationError>
        {
            let mut observation = self
                .1
                .borrow()
                .clone()
                .ok_or(eqm_application::VerificationError::Unavailable)?;
            if let Some((original, instant)) = self.2.take() {
                assert_eq!(observation.request, original);
                assert_ne!(request.identity(), original);
                assert_eq!(request.binding().evaluated_at, instant);
                observation.request = request.identity();
            }
            if let Some(key) = self.3.borrow().as_ref() {
                use eqm_application::VerificationMaterialRole::{Signature, TrustRoots};
                use eqm_engine::{VerificationCheck, VerificationDimension};
                use sigstore_verify::types::SignatureBytes;

                let originals = request.originals();
                let mut signatures = originals
                    .material
                    .values()
                    .filter(|value| value.role == Signature);
                let signature = signatures.next();
                let roots_match = originals
                    .material
                    .values()
                    .any(|value| value.role == TrustRoots && value.bytes == key.as_bytes());
                let valid = roots_match
                    && signatures.next().is_none()
                    && signature.is_some_and(|signature| {
                        key.verify(
                            originals.payload,
                            &SignatureBytes::from_bytes(signature.bytes),
                        )
                        .is_ok()
                    });
                let signature_check = if valid {
                    VerificationCheck::Passed
                } else {
                    observation.effective_trust = None;
                    VerificationCheck::Rejected
                };
                observation
                    .checks
                    .insert(VerificationDimension::Signature, signature_check);
            }
            Ok(observation)
        }
    }

    // This explicit test-only provider represents independently approved graph
    // authority. This fixture provides no current verification reports.
    struct SyntheticReleaseAuthority {
        graph: eqm_engine::FinalizedWorkspaceGraph,
        scope_bindings: eqm_domain::RequirementScenarioBindings,
        selection: eqm_application::PolicySelectionRequest,
        configuration: eqm_application::authority::ProtectedAuthorityConfiguration,
        evaluator_override: Option<eqm_application::authority::EvaluatorIdentity>,
        verifier: Option<std::rc::Rc<FixtureVerifier>>,
        selections: eqm_engine::ExpectedSelectionMap,
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64")
        ))]
        snapshot: Option<snapshot_fixture::SnapshotFixture>,
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64")
        ))]
        additional_required: BTreeSet<VerificationBinding>,
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    impl SyntheticReleaseAuthority {
        fn enable_lifecycle_test_signatures(&mut self) -> Result<(), Box<dyn Error>> {
            let verifier = self.verifier.as_deref().ok_or("synthetic verifier")?;
            self.snapshot
                .as_mut()
                .ok_or("release template")?
                .enable_test_signatures(verifier)
        }
    }

    fn synthetic_release_authority(
        root: &Path,
    ) -> Result<SyntheticReleaseAuthority, Box<dyn Error>> {
        let request =
            SessionRequest::new(Default::default(), crate::cli::CommandName::ReleaseCheck);
        let session = prepare(&request, root)?;
        // Explicit single-fixture authority input. This test-only mapping is
        // neither a production default nor a selection inferred from evidence.
        let full =
            eqm_domain::FullRequirementId::new("account.create.signup.otp#valid_code_advances")?;
        let end_to_end = session
            .finalized()
            .graph()
            .surfaces()
            .values()
            .filter(|surface| surface.id().as_str() == full.owner())
            .flat_map(|surface| surface.requirements().values())
            .any(|requirement| {
                requirement.id().as_str() == full.local()
                    && requirement.scope() == eqm_domain::RequirementScope::EndToEnd
            });
        let entries = if end_to_end {
            vec![(
                full,
                eqm_domain::ScenarioRef::new(
                    eqm_domain::ScenarioId::new("scenario.release_fixture")?,
                    eqm_domain::Revision::new(1)?,
                ),
            )]
        } else {
            Vec::new()
        };
        let scope_bindings = eqm_domain::RequirementScenarioBindings::new(entries)?;
        let selection = evaluation::selection_request(
            Some("consumer.critical_flow@1"),
            &["audience.default@1=region:us".to_owned()],
        )?;
        let configuration = configured_baseline::configuration(
            eqm_application::AuthorityRequest::new(eqm_engine::EvaluationMode::Release),
            &eqm_application::authority::BaselineMaterial {
                graph: session.finalized(),
                scope_bindings: &scope_bindings,
                selection: selection.clone(),
                expected_selections: Default::default(),
            },
        )?;
        Ok(SyntheticReleaseAuthority {
            graph: session.finalized().clone(),
            scope_bindings,
            selection,
            configuration,
            evaluator_override: None,
            verifier: None,
            selections: BTreeMap::new(),
            #[cfg(any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(target_os = "linux", target_arch = "x86_64")
            ))]
            snapshot: None,
            #[cfg(any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(target_os = "linux", target_arch = "x86_64")
            ))]
            additional_required: BTreeSet::new(),
        })
    }

    impl eqm_application::AuthorityProvider for SyntheticReleaseAuthority {
        fn load_authority(
            &self,
            request: &eqm_application::AuthorityRequest,
        ) -> Result<eqm_application::ProtectedAuthority<'_>, eqm_application::AuthorityError>
        {
            if request.mode != eqm_engine::EvaluationMode::Release {
                return Err(eqm_application::AuthorityError::Invalid);
            }
            let observation = match &self.evaluator_override {
                Some(identity) => eqm_application::authority::EvaluatorObservation::from_operator(
                    *request,
                    identity.clone(),
                ),
                None => configured_baseline::observation(*request)?,
            };
            let authority = eqm_application::ProtectedAuthority::new(
                self.configuration.clone(),
                eqm_application::authority::BaselineMaterial {
                    graph: &self.graph,
                    scope_bindings: &self.scope_bindings,
                    selection: self.selection.clone(),
                    expected_selections: self.selections.clone(),
                },
            )
            .with_evaluator_observation(observation);
            Ok(match &self.verifier {
                Some(verifier) => authority.with_verifier(verifier.as_ref()),
                None => authority,
            })
        }
    }

    impl ReleaseTrustAuthority for SyntheticReleaseAuthority {
        fn graph_provider(&self) -> Option<&dyn eqm_application::AuthorityProvider> {
            Some(self)
        }
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64")
        ))]
        fn evaluate_snapshot(
            &self,
            candidate: &eqm_application::release::PreparedReleaseCandidate<'_>,
            prepared: &eqm_application::PreparedObligations<'_>,
            identities: &eqm_application::PreparedObligationIdentities,
        ) -> Result<Option<eqm_application::release::ReleaseSnapshot>, Box<dyn Error>> {
            let Some((fixture, verifier)) = self.snapshot.as_ref().zip(self.verifier.as_deref())
            else {
                return Ok(None);
            };
            fixture.evaluate(
                candidate,
                prepared,
                identities,
                verifier,
                &self.additional_required,
            )
        }
    }

    #[test]
    fn malformed_release_record_fails_before_gate_evaluation() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let request =
            SessionRequest::new(Default::default(), crate::cli::CommandName::ReleaseCheck);
        let session = prepare(&request, root)?;
        assert!(prepare_release_candidate(&session, &RepoPath::new("eqm.lock")?).is_err());
        Ok(())
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn matrix_assessments_share_release_and_runtime_verdicts() -> Result<(), Box<dyn Error>> {
        use eqm_engine::{MatrixKind, MatrixStatus};

        #[derive(Debug)]
        enum Observation {
            Complete,
            OppositeBoolean,
            MissingRoute,
            MissingIdentifier,
            NoAuthoredExposure,
            LowTrust,
            NoRuntimeReceipts,
            Expired,
        }

        const OTP: &str = "account.create.signup.otp";
        const IDENTIFIER: &str = "account.create.signup.identifier";
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let root = repository.path();
        let now = "2026-08-08T12:00:00Z".parse()?;
        let invocation = release_invocation("pass")?;
        let path = option(&invocation, "--release-record")
            .ok_or("release fixture path")?
            .to_owned();
        let selection = evaluation::release_selection_request(
            invocation.global.policy.as_deref(),
            &invocation.global.profiles,
            &invocation.global.scenarios,
        )?;
        let request = SessionRequest::at(invocation.global, invocation.command.name, now);
        let session = prepare(&request, root)?;
        let unit = OTP.parse()?;
        let target = TargetId::new("web")?;
        for (observation, expected_exposure, expected_release) in [
            (
                Observation::Complete,
                MatrixStatus::Pass,
                MatrixStatus::Pass,
            ),
            (
                Observation::OppositeBoolean,
                MatrixStatus::Fail,
                MatrixStatus::Fail,
            ),
            (
                Observation::MissingRoute,
                MatrixStatus::Unknown,
                MatrixStatus::Unknown,
            ),
            (
                Observation::MissingIdentifier,
                MatrixStatus::Pass,
                MatrixStatus::Unknown,
            ),
            (
                Observation::NoAuthoredExposure,
                MatrixStatus::Unknown,
                MatrixStatus::Unknown,
            ),
            (
                Observation::LowTrust,
                MatrixStatus::Unknown,
                MatrixStatus::Unknown,
            ),
            (
                Observation::NoRuntimeReceipts,
                MatrixStatus::Unknown,
                MatrixStatus::Unknown,
            ),
            (
                Observation::Expired,
                MatrixStatus::Unknown,
                MatrixStatus::Unknown,
            ),
        ] {
            // Each observation has its own store and immutable attempt history.
            let repository = release_fixture_with("pass", false, "signed_ci", |root| {
                each_target_only(root)?;
                if matches!(observation, Observation::NoAuthoredExposure) {
                    for (path, surface) in [
                        ("eqm/bindings/targets.toml", IDENTIFIER),
                        ("eqm/bindings/web_otp.toml", OTP),
                    ] {
                        rewrite_contract(
                            root,
                            path,
                            &format!(
                                "[[exposures]]\nsurface = \"{surface}\"\nstate = \"required\"\nroute = \"/signup\"\n\n"
                            ),
                            "",
                        )?;
                    }
                    return Ok(());
                }
                rewrite_contract(
                    root,
                    "eqm/bindings/web_otp.toml",
                    "[[evidence]]\nid = \"otp_behavior\"",
                    r#"[[exposures]]
surface = "account.create.signup.identifier"
state = "required"
route = "/signup/confirm"

[[exposures]]
surface = "account.create.signup.otp"
state = "prohibited"
route = "/signup/disabled"

[[exposures]]
surface = "account.create.signup.otp"
state = "required"

[[evidence]]
id = "otp_behavior""#,
                )
            })?;
            let root = repository.path();
            let mut authority =
                checked_release_authority_with_runtime(root, now, None, |runtime| {
                    runtime.facts.push(RuntimeFactDto {
                        surface: OTP.to_owned(),
                        dimension: "availability".to_owned(),
                        key: "enabled".to_owned(),
                        value: FactValueDto::Boolean(true),
                    });
                    runtime
                        .facts
                        .push(route_fact(OTP, "/signup/disabled", false));
                    if !matches!(observation, Observation::MissingRoute) {
                        runtime.facts.push(route_fact(
                            IDENTIFIER,
                            "/signup/confirm",
                            !matches!(observation, Observation::OppositeBoolean),
                        ));
                    }
                    match observation {
                        Observation::Complete => {
                            runtime.facts.push(route_fact(OTP, "/unrelated", false))
                        }
                        Observation::MissingIdentifier => {
                            runtime.facts.retain(|fact| {
                                fact.surface != IDENTIFIER || fact.key == "/signup/confirm"
                            });
                        }
                        Observation::LowTrust => runtime.claimed_trust = "trusted_ci".to_owned(),
                        Observation::Expired => {
                            runtime.expires_at = "2026-08-08T12:00:00Z".to_owned()
                        }
                        Observation::OppositeBoolean
                        | Observation::MissingRoute
                        | Observation::NoAuthoredExposure
                        | Observation::NoRuntimeReceipts => {}
                    }
                })?;
            if matches!(observation, Observation::NoRuntimeReceipts) {
                authority
                    .snapshot
                    .as_mut()
                    .ok_or("fixture typed release snapshot")?
                    .receipts
                    .retain(|binding, _| !matches!(binding.object, VerificationObject::Runtime(_)));
            }
            let session = prepare(&request, root)?;
            let mut assessed = assess_release(&session, &selection, &path, &authority)?;
            let universe = assessed
                .scope
                .as_ref()
                .ok_or("protected fixture scope")?
                .universe()
                .clone();
            let runtime = project_release_assessment(
                MatrixKind::Exposure,
                &universe,
                Some(&assessed),
                Some(&unit),
                Some(&target),
            )?;
            let release = project_release_assessment(
                MatrixKind::Release,
                &universe,
                Some(&assessed),
                Some(&unit),
                Some(&target),
            )?;
            let [exposure_cell] = runtime.cells.as_slice() else {
                return Err("one runtime comparison cell".into());
            };
            let [release_cell] = release.cells.as_slice() else {
                return Err("one release gate cell".into());
            };
            assert_eq!(
                exposure_cell.value.status, expected_exposure,
                "{observation:?}"
            );
            assert_eq!(
                release_cell.value.status, expected_release,
                "{observation:?}"
            );
            let cli = execute_with_authority(release_invocation("pass")?, root, now, &authority)?;
            let (status, exit_code, exposure) = match expected_release {
                MatrixStatus::Pass => ("pass", 0, "runtime_facts:match"),
                MatrixStatus::Fail => ("fail", 1, "runtime_facts:mismatch"),
                MatrixStatus::Unknown => ("unknown", 7, "runtime_facts:unknown"),
                _ => return Err("unexpected release assertion state".into()),
            };
            assert_eq!(
                cli.exit_code, exit_code,
                "{observation:?}: {}",
                cli.payload.json
            );
            assert_eq!(
                cli.payload.json["result"]["status"], status,
                "{observation:?}"
            );
            assert_eq!(
                cli.payload.json["result"]["exposure"],
                json!([exposure]),
                "{observation:?}"
            );
            assert_eq!(
                cli.payload.json["result"]["subject"]["record_digest"],
                assessed.record.record_digest
            );
            let reason = match observation {
                Observation::Complete => None,
                Observation::OppositeBoolean => Some((
                    "EQM-E0503",
                    "The verified runtime disabled a required exposure.",
                    Some("at /signup/confirm."),
                )),
                Observation::MissingRoute => Some((
                    "EQM-E0502",
                    "The verified observation omits the required exposure fact.",
                    Some("at /signup/confirm."),
                )),
                Observation::MissingIdentifier => Some((
                    "EQM-E0502",
                    "The verified observation omits the required exposure fact.",
                    Some(IDENTIFIER),
                )),
                Observation::NoAuthoredExposure => Some((
                    "EQM-E0502",
                    "No applicable authored release exposure is available.",
                    None,
                )),
                Observation::LowTrust | Observation::NoRuntimeReceipts => Some((
                    "EQM-E0502",
                    "The runtime observation lacks independent signed CI verification.",
                    None,
                )),
                Observation::Expired => Some((
                    "EQM-E0502",
                    "The exact runtime observation has expired.",
                    None,
                )),
            };
            let diagnostics = cli.payload.json["diagnostics"]
                .as_array()
                .ok_or("release diagnostics")?;
            if let Some((code, reason, coordinate)) = reason {
                assert!(
                    diagnostics.iter().any(|diagnostic| {
                        diagnostic["code"] == code
                            && diagnostic["message"].as_str().is_some_and(|message| {
                                message.ends_with(reason)
                                    && coordinate
                                        .is_none_or(|coordinate| message.contains(coordinate))
                            })
                    }),
                    "{observation:?}: {diagnostics:?}"
                );
            } else {
                assert!(diagnostics.is_empty(), "{diagnostics:?}");
            }
            if expected_release == MatrixStatus::Pass {
                assert_eq!(cli.payload.json["result"]["conformance"], "conformant");
            }
            for (kind, expected) in [
                ("exposure", expected_exposure),
                ("release", expected_release),
            ] {
                let crate::cli::ParseOutcome::Run(parsed) = crate::cli::parse([
                    "--policy",
                    "consumer.critical_flow@1",
                    "--profile",
                    "audience.default@1=region:us",
                    "matrix",
                    kind,
                    "--release-record",
                    &path,
                    "--target",
                    "web",
                    "--unit",
                    unit.as_str(),
                    "--format",
                    "json",
                ])?
                else {
                    return Err("protected matrix CLI fixture".into());
                };
                let output = super::super::matrix::execute_with_authority(
                    parsed,
                    root,
                    Some(now),
                    &authority,
                )?
                .payload
                .json;
                let expected = match expected {
                    MatrixStatus::Pass => "satisfied",
                    MatrixStatus::Fail => "failed",
                    MatrixStatus::Unknown => "unknown",
                    _ => return Err("unexpected matrix assertion state".into()),
                };
                assert_eq!(
                    output["result"]["cells"][0]["status"], expected,
                    "{observation:?}: {kind}"
                );
                let codes = &output["result"]["cells"][0]["diagnostic_codes"];
                if let Some((code, _, _)) = reason.filter(|_| {
                    kind == "release" || !matches!(observation, Observation::MissingIdentifier)
                }) {
                    assert_eq!(codes, &json!([code]), "{observation:?}: {kind}");
                } else {
                    assert_eq!(codes, &json!([]), "{observation:?}: {kind}");
                }
            }
            if matches!(observation, Observation::OppositeBoolean) {
                let reason = assessed
                    .outcome
                    .exposure_diagnostics
                    .all()
                    .next()
                    .ok_or("exposure mismatch reason")?
                    .clone();
                let unrelated = Diagnostic::new(
                    DiagnosticCode::from_number(502).ok_or("unknown diagnostic code")?,
                    Severity::Warning,
                    "Unrelated exposure finding.".to_owned(),
                    None,
                    Vec::new(),
                    None,
                )?;
                let other_unit = UnitId::new(IDENTIFIER)?;
                for _ in 0..64 {
                    assessed
                        .outcome
                        .exposure_diagnostics
                        .insert(Some(other_unit.clone()), unrelated.clone());
                }
                assert_eq!(
                    assessed.matrix_exposure_diagnostics(&runtime)?,
                    vec![reason.clone()]
                );
                let release_diagnostics = assessed.matrix_exposure_diagnostics(&release)?;
                assert_eq!(release_diagnostics.len(), 65);
                assert_eq!(release_diagnostics[64].code(), reason.code());
            }
            let retained = assessed.subject.clone();
            assessed.subject = ReleaseRecord::new(
                target.clone(),
                retained.app_version().clone(),
                retained.build_number().clone(),
                retained.source_commit().clone(),
                retained.artifact_digest(),
                retained.channel(),
                retained.released_at(),
                retained.producer().clone(),
                retained.claimed_trust(),
                Sha256Digest::hash_content(b"foreign same-target release record"),
            );
            assert!(matches!(
                project_release_assessment(
                    MatrixKind::Exposure,
                    &universe,
                    Some(&assessed),
                    Some(&unit),
                    Some(&target),
                ),
                Err(eqm_engine::MatrixError::ForeignAssessmentContext)
            ));
            let other_target = TargetId::new("ios")?;
            assert!(universe.policy().required_targets().contains(&other_target));
            assessed.subject = ReleaseRecord::new(
                other_target,
                retained.app_version().clone(),
                retained.build_number().clone(),
                retained.source_commit().clone(),
                retained.artifact_digest(),
                retained.channel(),
                retained.released_at(),
                retained.producer().clone(),
                retained.claimed_trust(),
                retained.record_digest(),
            );
            assert!(matches!(
                project_release_assessment(
                    MatrixKind::Release,
                    &universe,
                    Some(&assessed),
                    Some(&unit),
                    None,
                ),
                Err(eqm_engine::MatrixError::ForeignAssessmentContext)
            ));
        }
        let unverified = assess_release(&session, &selection, &path, &UnconfiguredTrust)?;
        assert_eq!(unverified.outcome.status, ReleaseGateStatus::Unknown);
        assert!(unverified.outcome.runtime.is_empty());
        use crate::cli::{ParseOutcome, parse};
        for kind in ["exposure", "release"] {
            let ParseOutcome::Run(parsed) = parse([
                "--policy",
                "consumer.critical_flow@1",
                "--profile",
                "audience.default@1=region:us",
                "matrix",
                kind,
                "--release-record",
                &path,
                "--target",
                "web",
                "--format",
                "json",
            ])?
            else {
                return Err("matrix release fixture request".into());
            };
            let output = super::super::matrix::execute(parsed, root)?.payload.json;
            assert_eq!(output["context"]["mode"], "release");
            assert_eq!(output["result"]["cells"][0]["status"], "unknown");
            assert!(
                output["result"]["columns"][0]["label"]
                    .as_str()
                    .is_some_and(|label| label.contains(&unverified.record.record_digest))
            );
            assert!(
                output["diagnostics"]
                    .as_array()
                    .ok_or("matrix diagnostics")?
                    .iter()
                    .any(|entry| {
                        entry["code"] == "EQM-E0502"
                            && entry["message"]
                                == "Independent protected release authority is unavailable."
                    })
            );
        }
        let ParseOutcome::Run(filtered) = parse([
            "--policy",
            "consumer.critical_flow@1",
            "--profile",
            "audience.default@1=region:us",
            "matrix",
            "release",
            "--release-record",
            &path,
            "--target",
            "ios",
            "--format",
            "json",
        ])?
        else {
            return Err("unverified matrix fixture with filtered release target".into());
        };
        let output = super::super::matrix::execute(filtered, root)?.payload.json;
        assert!(
            output["diagnostics"]
                .as_array()
                .ok_or("matrix diagnostics")?
                .iter()
                .any(|entry| {
                    entry["code"] == "EQM-E0502"
                        && entry["message"]
                            == "Independent protected release authority is unavailable."
                })
        );
        Ok(())
    }

    #[test]
    fn authored_claims_and_outcomes_cannot_supply_current_verification()
    -> Result<(), Box<dyn Error>> {
        for (name, failed, claim, expected_status, expected_exit) in [
            ("pass", false, "signed_ci", "unknown", 7),
            ("fail", true, "signed_ci", "unknown", 7),
            ("unknown", false, "trusted_ci", "unknown", 7),
        ] {
            let repository = release_fixture_with(name, failed, claim, each_target_only)?;
            let parsed = release_invocation(name)?;
            let execution = execute_with_authority(
                parsed,
                repository.path(),
                "2026-08-08T12:00:00Z".parse()?,
                &synthetic_release_authority(repository.path())?,
            )?;
            assert_eq!(
                execution.exit_code, expected_exit,
                "{name}: {}",
                execution.payload.json
            );
            assert_eq!(
                execution.payload.json["result"]["status"], expected_status,
                "{name}"
            );

            if name == "pass" {
                let unverified = execute_with_authority(
                    release_invocation(name)?,
                    repository.path(),
                    "2026-08-08T12:00:00Z".parse()?,
                    &UnconfiguredTrust,
                )?;
                assert_eq!(unverified.exit_code, 7);
                assert_eq!(unverified.payload.json["result"]["status"], "unknown");
            }
        }
        Ok(())
    }

    /// RF79 real-ingress control: the authored full-scope signup fixture keeps its
    /// exact end-to-end scenario obligation, so ordinary web target evidence can never
    /// authorize the release and the coordinate stays visible and unresolved.
    #[test]
    fn full_scope_signup_rejects_incomplete_non_target_evidence() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture("pass", false, "signed_ci")?;
        assert_non_authorizing(repository.path(), "pass")?;
        assert!(
            non_target_keys(repository.path())?
                .iter()
                .any(|key| matches!(key.subject, ScopeSubject::Scenario(_))),
            "the exact end-to-end scenario must remain visible"
        );
        Ok(())
    }

    /// RF79 real-ingress control: a single-member end-to-end target set still
    /// cannot be satisfied by ordinary target evidence.
    #[test]
    fn single_member_scenario_rejects_ordinary_target_evidence() -> Result<(), Box<dyn Error>> {
        let repository =
            release_fixture_with("pass", false, "signed_ci", single_member_target_set)?;
        assert_non_authorizing(repository.path(), "pass")?;
        let web = TargetId::new("web")?;
        assert!(
            non_target_keys(repository.path())?
                .iter()
                .any(|key| matches!(
                    &key.subject,
                    ScopeSubject::Scenario(scope) if scope.selected_targets().len() == 1 && scope.selected_targets().contains(&web) && scope.participants().len() == 2
                )),
            "a repeated-actor single-target scenario must remain independently required"
        );
        Ok(())
    }

    /// RF79 real-ingress control: a declared provider requirement cannot be
    /// satisfied by ordinary target evidence for the wrong provider subject.
    #[test]
    fn provider_scope_rejects_ordinary_target_evidence() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", wrong_provider_scope)?;
        assert_non_authorizing(repository.path(), "pass")?;
        assert!(
            non_target_keys(repository.path())?
                .iter()
                .any(|key| matches!(key.subject, ScopeSubject::CheckedProvider(_))),
            "the provider coordinate must remain visible and unresolved"
        );
        Ok(())
    }

    #[test]
    fn exact_each_target_scope_still_requires_receipts() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let execution = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &synthetic_release_authority(repository.path())?,
        )?;
        assert_eq!(
            execution.payload.json["result"]["status"], "unknown",
            "{}",
            execution.payload.json
        );
        assert_eq!(execution.exit_code, 7);
        assert!(
            non_target_keys(repository.path())?.is_empty(),
            "the each-target-only control must not carry non-target scope"
        );
        Ok(())
    }

    #[test]
    fn missing_graph_authority_precedes_input_acquisition() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        // If read, this invalid evidence would fail. Missing graph authority must
        // return Unknown before acquisition rather than grade a candidate graph.
        fs::write(
            repository.path().join(".eqm/results/invalid.json"),
            "{\"x\":1,\"x\":2}",
        )?;
        let execution = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00.000000123Z".parse()?,
            &UnconfiguredTrust,
        )?;
        assert_eq!(execution.exit_code, 7);
        assert_eq!(execution.payload.json["result"]["status"], "unknown");
        assert_eq!(execution.payload.json["result"]["conformance"], "unknown");
        assert_eq!(
            execution.payload.json["result"]["exposure"][0],
            "protected_authority:unknown"
        );
        assert_eq!(
            execution.payload.json["context"]["evaluated_at"],
            "2026-08-08T12:00:00.000000123Z"
        );
        Ok(())
    }

    #[test]
    fn actual_release_rejects_foreign_protected_definitions() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let foreign = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let path = foreign.path().join("eqm/policies/release.toml");
        fs::write(
            &path,
            fs::read_to_string(&path)?.replace("minimum_count = 1", "minimum_count = 2"),
        )?;
        let authority = synthetic_release_authority(foreign.path())?;
        let candidate = synthetic_release_authority(repository.path())?;
        assert_ne!(authority.graph.graph(), candidate.graph.graph());
        let error = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &authority,
        )
        .err()
        .ok_or("foreign protected graph admitted")?;
        assert!(
            matches!(
                error.downcast_ref::<eqm_application::ProtectedPreparationError>(),
                Some(eqm_application::ProtectedPreparationError::CandidateMismatch)
            ),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn operator_baseline_pin_rejects_candidate_matched_provider_before_evidence()
    -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let pinned = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let policy = pinned.path().join("eqm/policies/release.toml");
        let stronger =
            fs::read_to_string(&policy)?.replace("minimum_count = 1", "minimum_count = 2");
        fs::write(policy, stronger)?;
        let mut provider = synthetic_release_authority(repository.path())?;
        provider.configuration = synthetic_release_authority(pinned.path())?.configuration;
        let runtime_directory = repository.path().join(".eqm/runtime-facts");
        fs::create_dir_all(&runtime_directory)?;
        fs::write(runtime_directory.join("bad.json"), b"invalid test input")?;

        let error = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &provider,
        )
        .err()
        .ok_or("provider with a different baseline pin was admitted")?;
        assert!(
            matches!(
                error.downcast_ref::<eqm_application::ProtectedPreparationError>(),
                Some(eqm_application::ProtectedPreparationError::Authority(
                    AuthorityError::Invalid
                ))
            ),
            "{error}"
        );
        let failure = crate::failure::execution_failure(
            crate::cli::CommandName::ReleaseCheck,
            error.as_ref(),
        );
        assert_eq!(
            failure.error.code,
            eqm_protocol::CommandFailureCode::InvalidAuthority
        );
        assert_eq!(failure.error.exit_code, 7);
        Ok(())
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn missing_mandatory_trust_cannot_disappear_from_release_gate() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let root = repository.path();
        let now = "2026-08-08T12:00:00Z".parse()?;
        let mut authority = checked_release_authority(root, now)?;
        let evaluate = |authority: &SyntheticReleaseAuthority| {
            execute_with_authority(release_invocation("pass")?, root, now, authority)
        };
        let control = evaluate(&authority)?;
        assert_eq!(control.exit_code, 0, "{}", control.payload.json);
        assert_eq!(control.payload.json["result"]["status"], "pass");
        let families: [fn(&VerificationObject) -> bool; 3] = [
            |object| matches!(object, VerificationObject::Evidence(_)),
            |object| matches!(object, VerificationObject::Release(_)),
            |object| matches!(object, VerificationObject::Runtime(_)),
        ];
        for family in families {
            let receipts = &mut authority
                .snapshot
                .as_mut()
                .ok_or("fixture snapshot")?
                .receipts;
            let held = receipts.clone();
            let binding = receipts
                .keys()
                .find(|binding| family(&binding.object))
                .ok_or("fixture has no receipt for the mandatory family")?
                .clone();
            receipts.remove(&binding);
            let incomplete = evaluate(&authority)?;
            assert_eq!(
                incomplete.exit_code, 7,
                "missing {:?}: {}",
                binding.object, incomplete.payload.json
            );
            let receipts = &mut authority
                .snapshot
                .as_mut()
                .ok_or("fixture snapshot")?
                .receipts;
            receipts.retain(|binding, _| !family(&binding.object));
            let incomplete = evaluate(&authority)?;
            assert_eq!(
                incomplete.exit_code, 7,
                "missing family for {:?}: {}",
                binding.object, incomplete.payload.json
            );
            assert_eq!(incomplete.payload.json["result"]["status"], "unknown");
            authority
                .snapshot
                .as_mut()
                .ok_or("fixture snapshot")?
                .receipts = held;
        }
        let baseline = authority
            .snapshot
            .as_ref()
            .ok_or("fixture snapshot")?
            .receipts
            .keys()
            .next()
            .ok_or("fixture reports")?
            .clone();
        authority.additional_required.insert(VerificationBinding {
            object: VerificationObject::Candidate(Sha256Digest::hash_content(
                b"required candidate manifest",
            )),
            ..baseline
        });
        assert_eq!(evaluate(&authority)?.exit_code, 7);
        authority.additional_required.clear();
        let (release_digest, trust_configuration) = authority
            .snapshot
            .as_ref()
            .ok_or("fixture snapshot")?
            .receipts
            .keys()
            .find_map(|binding| match binding.object {
                VerificationObject::Release(digest) => Some((digest, binding.trust_configuration)),
                _ => None,
            })
            .ok_or("fixture release proof")?;
        let mut alternate = configured_baseline::evaluator_identity()?;
        alternate.configuration =
            Sha256Digest::hash_content(b"different authorized evaluator settings");
        let expectation = authority
            .snapshot
            .as_ref()
            .ok_or("fixture snapshot")?
            .retained_release_expectation()?;
        authority.configuration = configured_baseline::configuration_with_pins(
            eqm_application::AuthorityRequest::new(eqm_engine::EvaluationMode::Release)
                .with_release_context(Some(release_digest)),
            &eqm_application::authority::BaselineMaterial {
                graph: &authority.graph,
                scope_bindings: &authority.scope_bindings,
                selection: authority.selection.clone(),
                expected_selections: authority.selections.clone(),
            },
            alternate.clone(),
            trust_configuration,
        )?
        .with_release_expectation(expectation)?;
        authority.evaluator_override = Some(alternate);
        let foreign = evaluate(&authority)?;
        assert_eq!(foreign.exit_code, 7);
        assert_eq!(
            foreign.payload.json["result"]["exposure"][0],
            "runtime_facts:unknown"
        );
        Ok(())
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn parsed_release_cli_exercises_pass_fail_and_unknown_with_exact_inputs()
    -> Result<(), Box<dyn Error>> {
        // The standard end-to-end gate selects this exact test name.
        let now = "2026-08-08T12:00:00Z".parse()?;
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let root = repository.path();
        let mut authority = checked_release_authority(root, now)?;
        let execute = |authority: &SyntheticReleaseAuthority| {
            execute_with_authority(release_invocation("pass")?, root, now, authority)
        };
        let passed = execute(&authority)?;
        assert_eq!(passed.exit_code, 0, "{}", passed.payload.json);
        assert_eq!(passed.payload.json["result"]["status"], "pass");
        assert_eq!(
            passed.payload.human,
            "release gate: pass (shadow assessment)"
        );
        authority
            .snapshot
            .as_mut()
            .ok_or("fixture typed release snapshot")?
            .receipts
            .retain(|binding, _| !matches!(binding.object, VerificationObject::Evidence(_)));
        let unknown = execute(&authority)?;
        assert_eq!(unknown.exit_code, 7, "{}", unknown.payload.json);
        assert_eq!(unknown.payload.json["result"]["status"], "unknown");

        let repository = release_fixture_with("pass", false, "signed_ci", with_manual_review)?;
        let root = repository.path();
        let authority = checked_release_authority(root, now)?;
        let rejected = execute_with_authority(release_invocation("pass")?, root, now, &authority)?;
        assert_eq!(rejected.exit_code, 1, "{}", rejected.payload.json);
        assert_eq!(rejected.payload.json["result"]["status"], "fail");
        Ok(())
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn independently_verified_failed_manual_review_blocks_release() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", with_manual_review)?;
        let root = repository.path();
        let now = "2026-08-08T12:00:00Z".parse()?;
        let authority = checked_release_authority(root, now)?;
        let invocation = release_invocation("pass")?;
        let record_path = RepoPath::new(
            option(&invocation, "--release-record").ok_or("fixture release record")?,
        )?;
        let selection = evaluation::release_selection_request(
            invocation.global.policy.as_deref(),
            &invocation.global.profiles,
            &invocation.global.scenarios,
        )?;
        let session = prepare(
            &SessionRequest::at(invocation.global.clone(), invocation.command.name, now),
            root,
        )?;
        let execution = execute_with_authority(invocation, root, now, &authority)?;
        let result = &execution.payload.json["result"];
        assert_eq!(execution.exit_code, 1, "{result}");
        assert_eq!(result["status"], "fail");
        assert_eq!(result["conformance"], "nonconformant");
        assert_eq!(result["exposure"], json!(["runtime_facts:match"]));
        assert_eq!(result["waivers"], json!([]));

        let candidate = prepare_release_candidate(&session, &record_path)?;
        let prepared = candidate.prepare_authority(&selection, authority.graph_provider())?;
        let selected =
            eqm_application::prepare_expected_selections(session.finalized(), &prepared, None)?;
        let identities =
            eqm_application::prepare_obligation_identities(session.finalized(), &selected)?;
        let snapshot = authority
            .evaluate_snapshot(&candidate, &prepared, &identities)?
            .ok_or("protected review snapshot")?;
        assert_eq!(snapshot.record_trust(), Some(TrustLevel::SignedCi));
        assert_eq!(snapshot.runtime_trust(), Some(TrustLevel::SignedCi));
        assert_eq!(snapshot.effective_trust(), Some(TrustLevel::SignedCi));
        let participant = snapshot
            .conformance()
            .target(&TargetId::new("web")?)
            .ok_or("fixture target")?;
        assert!(participant.required().len() > 1);
        let decisions = snapshot.conformance().resolution().facets();
        let selections = identities
            .universe()
            .expected_selections()
            .ok_or("protected review selections")?;
        let mut failed = 0;
        for key in participant.required() {
            if selections[key][0].kind() == eqm_domain::EvidenceKind::ManualReview {
                assert_eq!(decisions[key], FacetStatus::Failed);
                failed += 1;
            } else {
                assert_eq!(decisions[key], FacetStatus::Satisfied);
            }
        }
        assert_eq!(failed, 1);
        Ok(())
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn only_the_exact_contributing_release_waiver_is_emitted() -> Result<(), Box<dyn Error>> {
        for (approval, status, waivers) in [
            (WaiverFixture::ForeignRelease, "fail", json!([])),
            (
                WaiverFixture::Exact,
                "conditional",
                json!(["waiver.fixture.release"]),
            ),
        ] {
            let repository = release_fixture_with("pass", false, "signed_ci", |root| {
                with_manual_review(root)?;
                let declaration = root.join("eqm/waivers/release.toml");
                let document = fs::read_to_string(&declaration)?
                    .replace("controls = [\"behavior\"]", "controls = []")
                    .replace("#six_decimal_digits", "#email_default")
                    .replace(
                        "account.create.signup.otp",
                        "account.create.signup.identifier",
                    );
                fs::write(declaration, document)?;
                rewrite_contract(
                    root,
                    "eqm/policies/release.toml",
                    "required_controls = [\"behavior\"]",
                    "required_controls = []",
                )
            })?;
            let root = repository.path();
            let now = "2026-08-08T12:00:00Z".parse()?;
            let authority = checked_release_authority_with_waiver(root, now, Some(approval))?;
            let execution =
                execute_with_authority(release_invocation("pass")?, root, now, &authority)?;
            let result = &execution.payload.json["result"];
            assert_eq!(execution.exit_code, 1, "{result}");
            assert_eq!(result["status"], status);
            assert_eq!(result["waivers"], waivers);
        }
        Ok(())
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    fn with_manual_review(root: &Path) -> Result<(), Box<dyn Error>> {
        each_target_only(root)?;
        let path = root.join("eqm/bindings/targets.toml");
        let authored = fs::read_to_string(&path)?;
        let (prefix, _) = authored
            .split_once("[[evidence]]")
            .ok_or("fixture evidence spec")?;
        fs::write(
            path,
            format!(
                "{prefix}{}",
                r#"[[evidence]]
id = "identifier_behavior"
kind = "manual_review"
requirements = ["account.create.signup.identifier#email_default"]
facets = ["behavior"]
"#
            ),
        )?;
        Ok(())
    }

    #[test]
    fn v1_inventory_assertion_does_not_supply_a_frozen_release_snapshot()
    -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", |root| {
            each_target_only(root)?;
            let path = root.join("eqm/bindings/targets.toml");
            let text = fs::read_to_string(&path)?;
            let (prefix, _) = text
                .split_once("[[evidence]]")
                .ok_or("fixture evidence spec")?;
            fs::write(
                path,
                format!(
                    "{prefix}{}",
                    r#"[[evidence]]
id = "identifier_behavior"
kind = "static_inventory"
requirements = ["account.create.signup.identifier#email_default"]
facets = ["behavior"]
[evidence.selector]
kind = "inventory"
record_type = "route"
key = "/signup"
"#
                ),
            )?;
            Ok(())
        })?;
        let root = repository.path();
        let now = "2026-08-08T12:00:00Z".parse()?;
        let authority = checked_release_authority(root, now)?;
        let session = prepare(
            &SessionRequest::at(
                Default::default(),
                crate::cli::CommandName::ReleaseCheck,
                now,
            ),
            root,
        )?;
        let paths = attest::evidence_paths(&session, &BTreeSet::new())?;
        let evidence = attest::read_evidence_set(&session, &paths)?;
        let inventory = evidence
            .iter()
            .find(|value| matches!(value.payload, EvidencePayloadDto::StaticInventory { .. }))
            .ok_or("checked inventory assertion")?;
        assert_eq!(inventory.claimed_trust, "signed_ci");
        let execution = execute_with_authority(release_invocation("pass")?, root, now, &authority)?;
        assert_eq!(execution.exit_code, 7, "{}", execution.payload.json);
        assert_eq!(
            execution.payload.json["result"]["exposure"][0],
            "runtime_facts:unknown"
        );
        Ok(())
    }

    fn checked_release_authority(
        root: &Path,
        now: UtcInstant,
    ) -> Result<SyntheticReleaseAuthority, Box<dyn Error>> {
        checked_release_authority_with_waiver(root, now, None)
    }

    enum WaiverFixture {
        ForeignRelease,
        Exact,
    }

    fn checked_release_authority_with_waiver(
        root: &Path,
        now: UtcInstant,
        waiver_fixture: Option<WaiverFixture>,
    ) -> Result<SyntheticReleaseAuthority, Box<dyn Error>> {
        checked_release_authority_with_runtime(root, now, waiver_fixture, |_| {})
    }

    fn checked_release_authority_with_runtime(
        root: &Path,
        now: UtcInstant,
        waiver_fixture: Option<WaiverFixture>,
        configure_runtime: impl FnOnce(&mut RuntimeFactsDto),
    ) -> Result<SyntheticReleaseAuthority, Box<dyn Error>> {
        checked_release_authority_with_observations(
            root,
            now,
            now,
            waiver_fixture,
            None,
            |_| {},
            configure_runtime,
        )
    }

    fn checked_release_authority_with_observations(
        root: &Path,
        now: UtcInstant,
        evidence_at: UtcInstant,
        waiver_fixture: Option<WaiverFixture>,
        approved_manifest: Option<eqm_domain::SubjectManifestDigest>,
        configure_record: impl FnOnce(&mut Value),
        configure_runtime: impl FnOnce(&mut RuntimeFactsDto),
    ) -> Result<SyntheticReleaseAuthority, Box<dyn Error>> {
        use eqm_application::authority::{AuthorityProgram, BaselineMaterial};
        use eqm_application::trust::{
            MaterialValidity, SignerAuthorization, SignerIdentityKind, SignerPurpose,
            VerificationEligibility, verification_subject_digest,
        };
        use eqm_application::{VerificationMaterialRole, VerificationPolicy};
        use eqm_domain::{ExpectedSelectionManifest, ExpectedSelectionSource, SelectionCountUnit};
        use eqm_engine::EvaluationMode;

        let target = TargetId::new("web")?;
        let invocation = release_invocation("pass")?;
        let session = prepare(
            &SessionRequest::at(invocation.global, invocation.command.name, now),
            root,
        )?;
        let producer: eqm_domain::ProducerRef = "producer://ci/fixture/run-1".parse()?;
        let target_configuration =
            eqm_application::prepare_target_configuration(&session, &target)?.digest();
        let record_path = root.join(".eqm/releases/pass.generated.json");
        let mut record_value: Value = serde_json::from_slice(&fs::read(&record_path)?)?;
        record_value["producer"] = Value::String(producer.as_str().to_owned());
        configure_record(&mut record_value);
        record_value
            .as_object_mut()
            .ok_or("fixture release object")?
            .remove("record_digest");
        seal_field(&mut record_value, "record_digest")?;
        let release_bytes = serde_json::to_vec(&record_value)?;
        fs::write(record_path, &release_bytes)?;
        let (_, record) = ReleaseRecordDto::decode(&release_bytes)?;
        let runtime_paths =
            attest::optional_input_paths(&session, Path::new(".eqm/runtime-facts"))?;
        let [runtime_path] = runtime_paths.as_slice() else {
            return Err("fixture runtime snapshot missing".into());
        };
        let mut runtime = RuntimeFactsDto::from_exact_json(&fs::read(runtime_path)?)?;
        runtime.producer = producer.as_str().to_owned();
        runtime.subject.target_configuration_digest = target_configuration.to_string();
        runtime.subject.build_id = Some(record.build_number().as_str().to_owned());
        runtime.subject.artifact_digest = Some(record.artifact_digest().to_string());
        runtime.facts = vec![
            route_fact("account.create.signup.identifier", "/signup", true),
            route_fact("account.create.signup.otp", "/signup", true),
        ];
        configure_runtime(&mut runtime);
        runtime.facts.sort_unstable_by(|left, right| {
            (&left.surface, &left.dimension, &left.key).cmp(&(
                &right.surface,
                &right.dimension,
                &right.key,
            ))
        });
        let mut runtime = serde_json::to_value(runtime)?;
        runtime
            .as_object_mut()
            .ok_or("fixture runtime object")?
            .remove("facts_digest");
        let runtime_digest = seal_field(&mut runtime, "facts_digest")?;
        let runtime_bytes = serde_json::to_vec(&runtime)?;
        fs::write(runtime_path, &runtime_bytes)?;
        let repository = eqm_application::source::inspect_source_provenance(root)?;
        let subject = EvidenceSubject::new(
            repository.repository().clone(),
            Sha256Digest::hash_content(repository.repository().as_str().as_bytes()),
            EvidenceScopeSubject::Target(target.clone()),
            record.source_commit().clone(),
            Some(SelectorText::new(record.build_number().as_str())?),
            Some(record.artifact_digest()),
            target_configuration.as_digest(),
        );
        let mut authority = synthetic_release_authority(root)?;
        let draft = eqm_application::prepare_obligations_from_request(
            session.finalized(),
            EvaluationMode::Development,
            &authority.selection,
            None,
        )?;
        let graph = session.finalized().graph();
        for key in draft
            .universe()
            .coordinates()
            .iter()
            .filter(|key| key.subject == ScopeSubject::Target(target.clone()))
        {
            let (binding, spec) = graph
                .bindings()
                .values()
                .filter(|binding| binding.target() == &target && binding.unit() == &key.unit)
                .flat_map(|binding| binding.evidence().values().map(move |spec| (binding, spec)))
                .find(|(_, spec)| {
                    spec.requirements().contains(&key.requirement)
                        && spec.facets().contains(&key.facet)
                })
                .ok_or("fixture specification missing")?;
            let selected = ExpectedSelectionManifest::new(
                ExpectedSelectionSource {
                    binding: binding.id().clone(),
                    binding_revision: binding.revision(),
                    binding_digest: eqm_manifest::canonicalize_binding_v2(binding)?.digest(),
                    specification: spec.id().clone(),
                    specification_digest: eqm_manifest::canonicalize_evidence_spec_v2(spec)?
                        .digest(),
                    plan: eqm_domain::PlanId::new("plan.release")?,
                    campaign: eqm_domain::CampaignId::new("campaign.release")?,
                },
                spec.kind(),
                match spec.kind() {
                    eqm_domain::EvidenceKind::Test => SelectionCountUnit::LogicalTestCase,
                    eqm_domain::EvidenceKind::ManualReview => SelectionCountUnit::ReviewSlot,
                    eqm_domain::EvidenceKind::StaticInventory => SelectionCountUnit::InventoryFact,
                    _ => return Err("unexpected release fixture evidence kind".into()),
                },
                vec![eqm_domain::LogicalCaseId::new(
                    if spec.kind() == eqm_domain::EvidenceKind::ManualReview {
                        "review.release"
                    } else {
                        "case.release"
                    },
                )?],
                vec![],
                false,
            )?;
            authority.selections.insert(key.clone(), vec![selected]);
        }
        let evidence_grant = SignerAuthorization {
            signer: SelectorText::new("fixture@example.invalid")?,
            identity_kind: SignerIdentityKind::Email,
            issuer: SelectorText::new("fixture issuer")?,
            repository: subject.repository().clone(),
            repository_id: subject.repository_id_digest(),
            scope: subject.scope().clone(),
            grouped_manifest: None,
            purpose: SignerPurpose::Evidence,
        };
        let release_grant = SignerAuthorization {
            purpose: SignerPurpose::Release,
            ..evidence_grant.clone()
        };
        let runtime_grant = SignerAuthorization {
            purpose: SignerPurpose::Runtime,
            ..evidence_grant.clone()
        };
        let root_bytes = b"synthetic test trust root";
        let root_digest = Sha256Digest::hash_content(root_bytes);
        let signature = b"synthetic signature for fixture verifier";
        let revocation = serde_json::to_vec(&json!({
            "trustRoot": root_digest.to_string(),
            "signer": evidence_grant.credential_digest().to_string(),
            "revoked": false,
        }))?;
        let revocation_digest = Sha256Digest::hash_content(&revocation);
        let validity = MaterialValidity {
            valid_from: "2026-08-01T00:00:00Z".parse()?,
            expires_at: "2026-09-01T00:00:00Z".parse()?,
        };
        let policy = VerificationPolicy {
            verifier: "producer://release/test_baseline/test-verifier".parse()?,
            signer: evidence_grant.signer.clone(),
            issuer: evidence_grant.issuer.clone(),
            signer_authorization: evidence_grant.digest()?,
            additional_signer_authorizations: BTreeSet::from([
                release_grant.digest()?,
                runtime_grant.digest()?,
            ]),
            builder: "producer://ci/fixture/builder".parse()?,
            builder_parameters: Some(BTreeMap::new()),
            subjects: BTreeSet::from([verification_subject_digest(&subject, None)?]),
            eligibility: Some(VerificationEligibility {
                maximum_signature_age: DurationMillis::new(1_000)?,
                material_validity: BTreeMap::from([
                    (root_digest, validity),
                    (revocation_digest, validity),
                ]),
            }),
            producer,
            required_material: BTreeMap::from([
                (root_digest, VerificationMaterialRole::TrustRoots),
                (revocation_digest, VerificationMaterialRole::Revocation),
            ]),
        };
        let trust_configuration = policy.digest()?;
        let authority_request = eqm_application::AuthorityRequest::new(EvaluationMode::Release)
            .with_release_context(Some(record.record_digest()));
        authority.configuration = configured_baseline::configuration_with_pins(
            authority_request,
            &BaselineMaterial {
                graph: session.finalized(),
                scope_bindings: &authority.scope_bindings,
                selection: authority.selection.clone(),
                expected_selections: authority.selections.clone(),
            },
            configured_baseline::evaluator_identity()?,
            trust_configuration,
        )?;
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64")
        ))]
        {
            use eqm_application::authority::ProtectedReleaseExpectation;

            let subject_manifest =
                snapshot_fixture::subject_manifest_digest(&subject, target_configuration)?;
            authority.configuration =
                authority
                    .configuration
                    .with_release_expectation(ProtectedReleaseExpectation {
                        record: record.clone(),
                        subject_manifest: approved_manifest.unwrap_or(subject_manifest),
                    })?;
        }
        let verifier = std::rc::Rc::new(FixtureVerifier(
            AuthorityProgram {
                identity: policy.verifier.clone(),
                artifact: Sha256Digest::hash_content(b"test-verifier"),
            },
            std::cell::RefCell::new(None),
            std::cell::Cell::new(None),
            std::cell::RefCell::new(None),
        ));
        authority.verifier = Some(verifier.clone());
        if let Some(fixture) = waiver_fixture {
            let graph = session.finalized();
            let prepared = eqm_application::prepare_protected_obligations(
                graph,
                EvaluationMode::Release,
                &authority.selection,
                Some(&authority),
                Some(record.record_digest()),
            )?;
            let frozen = eqm_application::prepare_expected_selections(graph, &prepared, None)?;
            let identities = eqm_application::prepare_obligation_identities(graph, &frozen)?;
            let (key, identity) = identities
                .identities()
                .iter()
                .find(|(key, _)| {
                    key.subject == ScopeSubject::Target(target.clone())
                        && key.requirement.as_str()
                            == "account.create.signup.identifier#email_default"
                })
                .ok_or("manual review obligation")?;
            let mut coordinate = key.clone();
            if matches!(fixture, WaiverFixture::ForeignRelease) {
                coordinate.release_context =
                    Some(Sha256Digest::hash_content(b"other release context"));
                coordinate.release_record_digest = coordinate.release_context;
            }
            let waiver = graph
                .graph()
                .waivers()
                .values()
                .next()
                .ok_or("fixture waiver")?;
            let approval = eqm_application::authority::ProtectedWaiverApproval::from_operator(
                waiver.clone(),
                eqm_engine::WaiverContext {
                    coordinate,
                    identity: identity.digest(),
                    subject: subject.clone(),
                    target: target.clone(),
                    subjects: None,
                },
                waiver.approvers().clone(),
                now,
                Sha256Digest::hash_content(b"exact synthetic release waiver approval"),
            )?;
            authority.configuration = authority
                .configuration
                .with_waiver_approvals(vec![approval])?;
        }
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64")
        ))]
        if authority.selections.values().flatten().all(|selection| {
            matches!(
                selection.kind(),
                eqm_domain::EvidenceKind::Test | eqm_domain::EvidenceKind::ManualReview
            )
        }) {
            let prepared = eqm_application::prepare_protected_obligations(
                session.finalized(),
                EvaluationMode::Release,
                &authority.selection,
                Some(&authority),
                Some(record.record_digest()),
            )?;
            let frozen =
                eqm_application::prepare_expected_selections(session.finalized(), &prepared, None)?;
            let identities =
                eqm_application::prepare_obligation_identities(session.finalized(), &frozen)?;
            let snapshot = snapshot_fixture::SnapshotFixture::seed(
                snapshot_fixture::SnapshotSeed {
                    root: session.repository_root(),
                    graph: session.finalized(),
                    record: &record,
                    release_bytes,
                    runtime_digest: runtime_digest.parse()?,
                    runtime_bytes,
                    subject,
                    signer: snapshot_fixture::SignerFixture {
                        policy,
                        evidence: evidence_grant,
                        release: release_grant,
                        runtime: runtime_grant,
                        roots: root_bytes.to_vec(),
                        signature,
                        revocation,
                        signing: None,
                    },
                    selections: frozen
                        .universe()
                        .expected_selections()
                        .ok_or("protected release selections")?,
                    now,
                },
                &prepared,
                &identities,
                verifier.as_ref(),
                evidence_at,
            )?;
            authority.snapshot = Some(snapshot);
        }
        #[cfg(not(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64")
        )))]
        let _ = (evidence_at, approved_manifest);
        Ok(authority)
    }

    #[test]
    fn release_refuses_a_substituted_evaluator_before_reading_evidence()
    -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        let mut provider = synthetic_release_authority(repository.path())?;
        let mut alternate = configured_baseline::evaluator_identity()?;
        alternate.program.artifact =
            Sha256Digest::hash_content(b"another test evaluator executable");
        provider.evaluator_override = Some(alternate);
        let runtime_directory = repository.path().join(".eqm/runtime-facts");
        fs::create_dir_all(&runtime_directory)?;
        fs::write(runtime_directory.join("bad.json"), b"invalid test input")?;

        let error = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &provider,
        )
        .err()
        .ok_or("provider with a different evaluator was admitted")?;
        assert!(
            matches!(
                error.downcast_ref::<eqm_application::ProtectedPreparationError>(),
                Some(eqm_application::ProtectedPreparationError::Authority(
                    AuthorityError::EvaluatorMismatch
                ))
            ),
            "{error}"
        );
        let failure = crate::failure::execution_failure(
            crate::cli::CommandName::ReleaseCheck,
            error.as_ref(),
        );
        assert_eq!(
            failure.error.code,
            eqm_protocol::CommandFailureCode::InvalidAuthority
        );
        assert_eq!(failure.error.exit_code, 7);
        Ok(())
    }

    #[test]
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    fn current_release_count_cannot_substitute_for_checked_runtime() -> Result<(), Box<dyn Error>> {
        for count in [1, 2] {
            // Identical logical observations, with every identity generated
            // against its own exact graph. No stale-digest/scope failure masks
            // the stronger count: each required web coordinate has one result.
            let repository = release_fixture_with("pass", false, "signed_ci", |root| {
                each_target_only(root)?;
                let path = root.join("eqm/policies/release.toml");
                fs::write(
                    &path,
                    fs::read_to_string(&path)?
                        .replace("minimum_count = 1", &format!("minimum_count = {count}")),
                )?;
                Ok(())
            })?;
            let now = "2026-08-08T12:00:00Z".parse()?;
            let mut authority = checked_release_authority(repository.path(), now)?;
            authority
                .snapshot
                .as_mut()
                .ok_or("fixture typed evidence")?
                .receipts
                .retain(|binding, _| !matches!(binding.object, VerificationObject::Runtime(_)));
            let execution = execute_with_authority(
                release_invocation("pass")?,
                repository.path(),
                now,
                &authority,
            )?;
            assert_eq!(
                execution.payload.json["result"]["exposure"][0],
                "runtime_facts:unknown"
            );
            assert_eq!(
                execution.payload.json["result"]["status"], "unknown",
                "count={count}: {}",
                execution.payload.json
            );
            assert_eq!(
                execution.payload.json["result"]["conformance"],
                "nonconformant"
            );
            assert_eq!(execution.exit_code, 7);
        }
        Ok(())
    }

    #[test]
    fn actual_release_omissions_reject_without_development_defaults() -> Result<(), Box<dyn Error>>
    {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        for (policy, profiles, expected) in [
            (None, vec!["audience.default@1=region:us"], "policy ID"),
            (
                Some("consumer.critical_flow"),
                vec!["audience.default@1=region:us"],
                "explicit exact revision",
            ),
            (
                Some("consumer.critical_flow@1"),
                vec![],
                "explicitly selected",
            ),
            (
                Some("consumer.critical_flow@1"),
                vec!["audience.default=region:us"],
                "explicit exact revision",
            ),
            (
                Some("consumer.critical_flow@1"),
                vec!["audience.default@1"],
                "DimensionSelectionRequired",
            ),
        ] {
            let mut parsed = release_invocation("pass")?;
            parsed.global.policy = policy.map(str::to_owned);
            parsed.global.profiles = profiles.into_iter().map(str::to_owned).collect();
            let error = execute_with_authority(
                parsed,
                repository.path(),
                "2026-08-08T12:00:00Z".parse()?,
                &UnconfiguredTrust,
            )
            .err()
            .ok_or("release omission was admitted")?;
            assert!(
                matches!(
                    error.downcast_ref::<eqm_application::ProtectedPreparationError>(),
                    Some(eqm_application::ProtectedPreparationError::Preparation(_))
                ),
                "{error}"
            );
            assert!(error.to_string().contains(expected), "{expected}: {error}");
        }
        Ok(())
    }

    #[test]
    fn application_release_candidate_requires_the_exact_protected_selection()
    -> Result<(), Box<dyn Error>> {
        use eqm_application::{AuthorityError, ProtectedPreparationError};
        use eqm_engine::{AuthorityOrigin, EvaluationMode};

        let repository = release_fixture_with("pass", false, "signed_ci", |root| {
            each_target_only(root)?;
            let profile = root.join("eqm/profiles/default.toml");
            let authored = fs::read_to_string(&profile)?;
            fs::write(
                profile,
                authored.replace("values = [\"us\"]", "values = [\"us\", \"eu\"]"),
            )?;
            Ok(())
        })?;
        let root = repository.path();
        let now = "2026-08-08T12:00:00Z".parse()?;
        let authority = checked_release_authority(root, now)?;
        let invocation = release_invocation("pass")?;
        let path =
            RepoPath::new(option(&invocation, "--release-record").ok_or("release fixture")?)?;
        let session = prepare(
            &SessionRequest::at(invocation.global, invocation.command.name, now),
            root,
        )?;
        let candidate = prepare_release_candidate(&session, &path)?;
        let crate::cli::ParseOutcome::Run(matrix) =
            crate::cli::parse(["matrix", "release", "--release-record", path.as_str()])?
        else {
            return Err("matrix release fixture invocation".into());
        };
        let matrix_error = super::super::matrix::execute_at(matrix, root, Some(now))
            .err()
            .ok_or("release matrix accepted implicit policy defaults")?;
        assert!(matches!(
            matrix_error.downcast_ref::<ProtectedPreparationError>(),
            Some(ProtectedPreparationError::Preparation(_))
        ));
        let policy = Some("consumer.critical_flow@1");
        let profiles = ["audience.default@1=region:us".to_owned()];
        let development = evaluation::selection_request(policy, &profiles)?;
        assert!(matches!(
            candidate.prepare_authority(&development, authority.graph_provider()),
            Err(ProtectedPreparationError::ProtectedClaimsRequired)
        ));
        let exact = evaluation::release_selection_request(policy, &profiles, &[])?;
        assert!(matches!(
            candidate.prepare_authority(&exact, None),
            Err(ProtectedPreparationError::Authority(
                AuthorityError::MissingProvider
            ))
        ));
        let foreign = evaluation::release_selection_request(
            policy,
            &["audience.default@1=region:eu".to_owned()],
            &[],
        )?;
        let rejected = candidate
            .prepare_authority(&foreign, authority.graph_provider())
            .err()
            .ok_or("different exact profile value was admitted")?;
        assert!(
            matches!(
                rejected,
                ProtectedPreparationError::CandidateSelectionMismatch
            ),
            "{rejected}"
        );
        let prepared = candidate.prepare_authority(&exact, authority.graph_provider())?;
        let configuration = candidate.target_configuration();
        let (source, subject) = candidate.source_subject()?;
        let (_, record, _) = candidate.into_record();
        assert_eq!(prepared.universe().mode(), EvaluationMode::Release);
        assert_eq!(
            prepared.universe().authority_origin(),
            AuthorityOrigin::ProtectedBaseline
        );
        assert_eq!(
            prepared.universe().release_context(),
            Some(record.record_digest())
        );
        assert_eq!(subject.repository(), source.repository());
        assert_eq!(subject.source_commit(), record.source_commit());
        assert_eq!(subject.target_configuration_digest(), configuration);
        assert_eq!(
            subject.scope(),
            &EvidenceScopeSubject::Target(record.target().clone())
        );
        assert_eq!(subject.artifact_digest(), Some(record.artifact_digest()));
        assert_eq!(
            subject.build_id().map(SelectorText::as_str),
            Some(record.build_number().as_str())
        );
        Ok(())
    }

    #[test]
    fn release_command_rejects_a_different_candidate_scenario_map() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", |root| {
            let source =
                fs::read_to_string(root.join("eqm/contracts/scenario.release_fixture.toml"))?;
            fs::write(
                root.join("eqm/contracts/scenario.release_other.toml"),
                source.replace("scenario.release_fixture", "scenario.release_other"),
            )?;
            Ok(())
        })?;
        let root = repository.path();
        let authority = synthetic_release_authority(root)?;
        let mut request = release_invocation("pass")?;
        request.global.scenarios =
            vec!["account.create.signup.otp#valid_code_advances=scenario.release_other@1".into()]
                .into_boxed_slice();
        let error =
            execute_with_authority(request, root, "2026-08-08T12:00:00Z".parse()?, &authority)
                .err()
                .ok_or("candidate scenario substitution was admitted")?;
        assert!(
            matches!(
                error.downcast_ref::<eqm_application::ProtectedPreparationError>(),
                Some(eqm_application::ProtectedPreparationError::CandidateScopeMismatch)
            ),
            "{error}"
        );
        let failure = crate::failure::execution_failure(
            crate::cli::CommandName::ReleaseCheck,
            error.as_ref(),
        );
        assert_eq!(
            failure.error.code,
            eqm_protocol::CommandFailureCode::InvalidAuthority
        );
        assert_eq!(failure.error.exit_code, 7);
        Ok(())
    }

    #[test]
    fn generated_output_tree_preserves_the_unverified_result() -> Result<(), Box<dyn Error>> {
        let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
        // Additional generated output below `.eqm/` is neutral.
        fs::create_dir_all(repository.path().join(".eqm/extra"))?;
        fs::write(repository.path().join(".eqm/extra/more.json"), "{}")?;
        let execution = execute_with_authority(
            release_invocation("pass")?,
            repository.path(),
            "2026-08-08T12:00:00Z".parse()?,
            &synthetic_release_authority(repository.path())?,
        )?;
        assert_eq!(execution.payload.json["result"]["status"], "unknown");
        assert_eq!(execution.exit_code, 7);
        Ok(())
    }

    #[test]
    fn dirty_source_inspection_cannot_produce_pass_or_conditional() -> Result<(), Box<dyn Error>> {
        for mutation in [
            "tracked",
            "staged",
            "deleted",
            "untracked",
            "ignored",
            "tracked_output",
        ] {
            let repository = release_fixture_with("pass", false, "signed_ci", each_target_only)?;
            let root = repository.path();
            let authority = synthetic_release_authority(root)?;
            let clean = execute_with_authority(
                release_invocation("pass")?,
                root,
                "2026-08-08T12:00:00Z".parse()?,
                &authority,
            )?;
            assert_eq!(
                clean.exit_code, 7,
                "{mutation}: clean input still requires verified receipts: {}",
                clean.payload.json
            );
            assert_eq!(
                clean.payload.json["result"]["status"], "unknown",
                "{mutation}"
            );
            match mutation {
                "tracked" => fs::write(root.join("releases/pass.json"), "changed")?,
                "staged" => {
                    fs::write(root.join("releases/pass.json"), "changed")?;
                    git(root, &["add", "releases/pass.json"])?;
                }
                "deleted" => fs::remove_file(root.join("releases/pass.json"))?,
                "untracked" => fs::write(root.join("untracked.txt"), "new\n")?,
                "ignored" => {
                    fs::create_dir_all(root.join("generated"))?;
                    fs::write(root.join("generated/source.txt"), "x")?;
                }
                "tracked_output" => fs::write(root.join(".eqm/tracked.json"), "changed")?,
                _ => return Err("unknown mutation".into()),
            }
            let parsed = release_invocation("pass")?;
            let execution =
                execute_with_authority(parsed, root, "2026-08-08T12:00:00Z".parse()?, &authority)?;
            let status = execution.payload.json["result"]["status"].as_str();
            assert_ne!(status, Some("pass"), "{mutation} must not pass");
            assert_ne!(status, Some("conditional"), "{mutation} must not condition");
            assert_ne!(execution.exit_code, 0, "{mutation}");
        }
        Ok(())
    }

    #[test]
    fn concealed_index_entries_are_non_authorizing() -> Result<(), Box<dyn Error>> {
        for flag in ["--skip-worktree", "--assume-unchanged"] {
            let repository = release_fixture("pass", false, "signed_ci")?;
            let root = repository.path();
            git(root, &["update-index", flag, "releases/pass.json"])?;
            let parsed = release_invocation("pass")?;
            let result = execute_with_authority(
                parsed,
                root,
                "2026-08-08T12:00:00Z".parse()?,
                &synthetic_release_authority(repository.path())?,
            );
            assert!(result.is_err(), "{flag} must not authorize a clean claim");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn nested_concealed_source_cannot_produce_pass_or_conditional() -> Result<(), Box<dyn Error>> {
        for flag in ["--skip-worktree", "--assume-unchanged"] {
            let repository = release_fixture("pass", false, "signed_ci")?;
            let root = repository.path();
            let child = tempfile::tempdir()?;
            fixture_git(child.path(), &["init", "-q"])?;
            fs::write(child.path().join("child.txt"), "one\n")?;
            fixture_git(child.path(), &["add", "child.txt"])?;
            fixture_git(child.path(), &["commit", "-qm", "child"])?;
            add_fixture_submodule(root, child.path(), "sub")?;
            let child_root = root.join("sub");
            fs::write(child_root.join("child.txt"), "two\n")?;
            fixture_git(&child_root, &["update-index", flag, "child.txt"])?;
            let parsed = release_invocation("pass")?;
            let result = execute_with_authority(
                parsed,
                root,
                "2026-08-08T12:00:00Z".parse()?,
                &synthetic_release_authority(repository.path())?,
            );
            assert!(
                result.is_err(),
                "{flag}: nested concealment must not authorize a release"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn nested_symlink_escape_cannot_authorize_a_release() -> Result<(), Box<dyn Error>> {
        // The parent is dirty here, so this is deliberately a confinement
        // control, not a claimed clean-release exploit: the escaped nested
        // repository must surface as a typed unavailable inspection (Err),
        // rather than only ordinary dirty content.
        let repository = release_fixture("pass", false, "signed_ci")?;
        let root = repository.path();
        let external = tempfile::tempdir()?;
        let inner = external.path().join("sub");
        fs::create_dir_all(&inner)?;
        fixture_git(&inner, &["init", "-q"])?;
        fs::write(inner.join("inner.txt"), "one\n")?;
        fixture_git(&inner, &["add", "inner.txt"])?;
        fixture_git(&inner, &["commit", "-qm", "inner"])?;
        let head = git_output(&inner, &["rev-parse", "HEAD"])?;
        std::os::unix::fs::symlink(external.path(), root.join("escape"))?;
        fixture_git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},escape/sub"),
            ],
        )?;
        let parsed = release_invocation("pass")?;
        let result = execute_with_authority(
            parsed,
            root,
            "2026-08-08T12:00:00Z".parse()?,
            &synthetic_release_authority(repository.path())?,
        );
        assert!(
            result.is_err(),
            "a symlinked nested ancestor must not authorize a release"
        );
        Ok(())
    }

    fn release_invocation(name: &str) -> Result<ParsedCli, Box<dyn Error>> {
        let path = format!(".eqm/releases/{name}.generated.json");
        let ParseOutcome::Run(parsed) = parse([
            "release",
            "check",
            "--release-record",
            path.as_str(),
            "--profile",
            "audience.default@1=region:us",
            "--policy",
            "consumer.critical_flow@1",
            "--format",
            "json",
            "--no-progress",
        ])?
        else {
            return Err("unexpected help".into());
        };
        Ok(parsed)
    }

    pub(crate) fn release_fixture(
        name: &str,
        failed: bool,
        claim: &str,
    ) -> Result<tempfile::TempDir, Box<dyn Error>> {
        release_fixture_with(name, failed, claim, |_| Ok(()))
    }

    fn route_fact(surface: &str, route: &str, enabled: bool) -> RuntimeFactDto {
        RuntimeFactDto {
            surface: surface.to_owned(),
            dimension: "route".to_owned(),
            key: route.to_owned(),
            value: FactValueDto::Boolean(enabled),
        }
    }

    /// Materializes the signup fixture, applies one explicit authored transform,
    /// then prepares the real release ingress and writes the authored
    /// target-scoped evidence shared by the negative and positive controls. The
    /// authored full-scope fixture on disk is never modified.
    fn release_fixture_with(
        name: &str,
        failed: bool,
        claim: &str,
        transform: impl FnOnce(&Path) -> Result<(), Box<dyn Error>>,
    ) -> Result<tempfile::TempDir, Box<dyn Error>> {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/signup");
        let repository = tempfile::tempdir()?;
        copy_fixture(&source, repository.path())?;
        write_release_scene(repository.path(), &["web", "ios", "android"])?;
        transform(repository.path())?;
        git(repository.path(), &["init", "-q"])?;
        git(
            repository.path(),
            &[
                "remote",
                "add",
                "origin",
                "git@github.com:example/signup-fixture.git",
            ],
        )?;
        // A tracked file inside the reserved output tree exists so tests can prove
        // that a tracked change there is still non-authorizing.
        fs::create_dir_all(repository.path().join(".eqm"))?;
        fs::write(repository.path().join(".eqm/tracked.json"), "fixture")?;
        git(repository.path(), &["add", "."])?;
        git(repository.path(), &["add", "-f", ".eqm/tracked.json"])?;
        git(
            repository.path(),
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

        let parsed = release_invocation(name)?;
        let request = SessionRequest::new(parsed.global, parsed.command.name);
        let session = prepare(&request, repository.path())?;
        let (scope, _) =
            evaluation::prepare_scope(&session, None, &["audience.default".to_owned()], &[])?;
        let profile_values = local_acquisition_profiles(scope.selection())?;
        let profiles = serde_json::to_value(&profile_values)?;
        let commit = git_output(repository.path(), &["rev-parse", "HEAD"])?;
        let repository_identity = repository_identity(repository.path())?;
        let repository_digest =
            Sha256Digest::hash_content(repository_identity.as_bytes()).to_string();
        let workspace_digest = session.workspace_digest().to_string();
        let artifact_digest = Sha256Digest::hash_content(b"fixture-artifact").to_string();

        let mut record = json!({
            "schema":eqm_protocol::RELEASE_RECORD_SCHEMA.to_string(),
            "target":"web","app_version":"1.0.0","build_number":"42",
            "source_commit":commit,"artifact_digest":artifact_digest,"channel":"production",
            "released_at":"2026-08-08T00:00:00Z","producer":"producer://release/fixture/build-42",
            "claimed_trust":claim
        });
        let record_digest = seal_field(&mut record, "record_digest")?;
        fs::create_dir_all(repository.path().join(".eqm/releases"))?;
        fs::write(
            repository
                .path()
                .join(format!(".eqm/releases/{name}.generated.json")),
            serde_json::to_vec(&record)?,
        )?;

        let mut runtime = json!({
            "schema":eqm_protocol::RUNTIME_FACTS_SCHEMA.to_string(),
            "provider":"runtime.fixture",
            "subject":{
                "repository":repository_identity,"repository_id_digest":repository_digest,
                "scope":{"kind":"target","target":"web"},"source_commit":commit,
                "build_id":"42","artifact_digest":artifact_digest,
                "target_configuration_digest":workspace_digest
            },
            "target":"web","profile_values":profiles,
            "observed_at":"2026-08-08T00:00:00Z","expires_at":"2099-01-01T00:00:00Z",
            "facts":[{"surface":"account.create.signup.otp","dimension":"availability","key":"enabled","value":{"type":"boolean","value":true}}],
            "producer":"producer://runtime/fixture/snapshot-1","claimed_trust":claim
        });
        let runtime_digest = seal_field(&mut runtime, "facts_digest")?;
        let runtime_root = repository.path().join(".eqm/runtime-facts");
        fs::create_dir_all(&runtime_root)?;
        fs::write(
            runtime_root.join(format!(
                "{}.json",
                runtime_digest.trim_start_matches("sha256:")
            )),
            serde_json::to_vec(&runtime)?,
        )?;

        let (outcome, passed, failed_count) = if failed {
            ("failed", 0, 1)
        } else {
            ("passed", 1, 0)
        };
        let results = repository.path().join(".eqm/results");
        fs::create_dir_all(&results)?;
        let mut evidence_dtos = Vec::new();
        for (coordinate, unit, requirements, facets) in [
            (
                "binding.web.signup:identifier_behavior",
                "account.create.signup.identifier",
                vec!["account.create.signup.identifier#email_default"],
                vec!["behavior"],
            ),
            (
                "binding.web.signup_otp:otp_behavior",
                "account.create.signup.otp",
                vec!["account.create.signup.otp#six_decimal_digits"],
                vec!["accessibility", "behavior"],
            ),
            (
                "binding.web.signup_otp:otp_end_to_end",
                "account.create.signup.otp",
                vec!["account.create.signup.otp#valid_code_advances"],
                vec!["behavior"],
            ),
        ] {
            let (binding, spec) = coordinate.split_once(':').ok_or("fixture coordinate")?;
            let specification = session
                .finalized()
                .graph()
                .bindings()
                .get(&eqm_domain::BindingId::new(binding)?)
                .and_then(|binding| {
                    binding
                        .evidence()
                        .values()
                        .find(|value| value.id().as_str() == spec)
                })
                .ok_or("fixture evidence specification")?;
            let coordinate = Sha256Digest::hash_content(coordinate.as_bytes());
            let mut evidence = json!({
                "schema":eqm_protocol::EVIDENCE_RESULT_SCHEMA.to_string(),
                "subject":{
                    "repository":repository_identity,"repository_id_digest":repository_digest,
                    "scope":{"kind":"target","target":"web"},"source_commit":commit,
                    "build_id":"42","artifact_digest":artifact_digest,
                    "target_configuration_digest":workspace_digest
                },
                "target":"web","unit":unit,"requirements":requirements,"facets":facets,
                "kind":"test","evidence_spec_digest":coordinate.to_string(),
                "contract_digest":workspace_digest,"binding_digest":coordinate.to_string(),
                "policy_digest":workspace_digest,
                "runner_digest":Sha256Digest::hash_content(b"fixture-runner").to_string(),
                "adapter_digest":null,"runtime_facts_digest":runtime_digest,
                "release_record_digest":record_digest,"profile_values":profiles,
                "producer":"producer://ci/fixture/run-1","claimed_trust":claim,
                "observed_at":"2026-08-08T00:00:01Z",
                "payload":{"kind":"test","execution":{"attempts":[{"number":1,"outcome":outcome,"started_at":"2026-08-08T00:00:00Z","finished_at":"2026-08-08T00:00:01Z","message":null}],"counts":{"selected":1,"passed":passed,"failed":failed_count,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-08T00:00:00Z","finished_at":"2026-08-08T00:00:01Z"}},
                "attachments":[]
            });
            if specification.kind() == eqm_domain::EvidenceKind::StaticInventory {
                evidence["kind"] = Value::String(specification.kind().to_string());
                evidence["runner_digest"] = Value::Null;
                evidence["payload"] = json!({
                    "kind": "static_inventory",
                    "inventory_digest": Sha256Digest::hash_content(b"required fixture inventory").to_string(),
                    "counts": {"selected":1, "passed":1, "failed":0, "skipped":0, "filtered":0, "quarantined":0},
                });
            } else if specification.kind() == eqm_domain::EvidenceKind::ManualReview {
                // Keep the ordinary v1 fixture passing. The independently checked
                // v2 review in the frozen snapshot is the release input.
                evidence["kind"] = Value::String(specification.kind().to_string());
                evidence["runner_digest"] = Value::Null;
                evidence["payload"] = json!({
                    "kind": "manual_review",
                    "outcome": "passed",
                    "reviewer": "owner://team/release_review",
                    "message": null,
                });
            }
            let evidence_digest = seal_evidence(&mut evidence)?;
            let evidence_bytes = serde_json::to_vec(&evidence)?;
            fs::write(
                results.join(format!(
                    "{}.json",
                    evidence_digest.trim_start_matches("sha256:")
                )),
                &evidence_bytes,
            )?;
            evidence_dtos.push(EvidenceResultDto::from_json(&evidence_bytes)?);
        }
        let record_dto: ReleaseRecordDto = serde_json::from_value(record)?;
        for key in scope.derivation().obligations.keys().filter(
            |key| matches!(&key.subject, ScopeSubject::Target(target) if target.as_str() == "web"),
        ) {
            if !evidence_dtos.iter().any(|evidence| {
                evidence_coordinate_matches(&session, key, evidence, &record_dto, &profile_values)
            }) {
                return Err(format!("generated evidence did not match obligation {key:?}").into());
            }
        }
        Ok(repository)
    }

    /// Explicit synthetic positive control: the copied workspace keeps only
    /// each-target scope, proving the supported per-target release path without
    /// claiming full signup/scenario coverage. The authored full-scope fixture on
    /// disk is never modified.
    fn each_target_only(root: &Path) -> Result<(), Box<dyn Error>> {
        rewrite_contract(
            root,
            "eqm/contracts/otp.toml",
            "scope = \"end_to_end\"",
            "scope = \"each_target\"",
        )
    }

    /// Explicit synthetic control: exactly one target participates in the
    /// end-to-end requirement, so the target set has a single member. Ordinary
    /// target evidence must still not satisfy it.
    fn single_member_target_set(root: &Path) -> Result<(), Box<dyn Error>> {
        let directory = root.join("eqm/contracts");
        fs::write(
            directory.join("participation.signup.otp_advance.toml"),
            r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/participation.schema.json"
id = "participation.signup.otp_advance"
requirement = "account.create.signup.otp#valid_code_advances"
targets = ["web"]

[applicability]
always = true
"#,
        )?;
        for target in ["ios", "android"] {
            fs::write(
                directory.join(format!("participation.signup.otp_advance.{target}.toml")),
                format!(
                    r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/participation.schema.json"
id = "participation.signup.otp_advance.{target}"
requirement = "account.create.signup.otp#valid_code_advances"
targets = ["{target}"]

[applicability]
always = false
"#
                ),
            )?;
        }
        write_release_scene(root, &["web"])?;
        Ok(())
    }

    /// Authors the exact synthetic scenario, including a repeated role-bearing
    /// occurrence. It does not select a scope or fabricate build assignments.
    fn write_release_scene(root: &Path, targets: &[&str]) -> Result<(), Box<dyn Error>> {
        let mut text = String::from(
            "schema = \"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/scenario.schema.json\"\nid = \"scenario.release_fixture\"\nrevision = 1\n",
        );
        for (index, target) in targets.iter().enumerate() {
            text.push_str(&format!("\n[[participants]]\nid = \"actor_{index}\"\nrole = \"edge\"\n[participants.subject]\ntarget = \"{target}\"\n"));
        }
        let target = targets.first().ok_or("fixture actor absent")?;
        text.push_str(&format!("\n[[participants]]\nid = \"repeat_actor\"\nrole = \"observer\"\n[participants.subject]\ntarget = \"{target}\"\n\n[[dependencies]]\nfrom = \"repeat_actor\"\nto = \"actor_0\"\n"));
        fs::write(
            root.join("eqm/contracts/scenario.release_fixture.toml"),
            text,
        )?;
        Ok(())
    }

    /// Explicit synthetic control: a declared provider requirement exists, but
    /// only target-scoped web evidence is available for it. The release must
    /// reject the wrong provider rather than accept ordinary target evidence.
    fn wrong_provider_scope(root: &Path) -> Result<(), Box<dyn Error>> {
        fs::write(
            root.join("eqm/contracts/provider.required.toml"),
            r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/provider.schema.json"
id = "provider.required"
configuration_digest = "sha256:071ca2227754705837aa3ef9748ed59e9f8a015fd765c42f391a4cbc271c6d5e"
owners = ["owner://team/providers"]
"#,
        )?;
        rewrite_contract(
            root,
            "eqm.toml",
            "[targets.web]",
            "[targets.web]\nproviders = [\"provider.required\"]",
        )?;
        rewrite_contract(
            root,
            "eqm/contracts/otp.toml",
            "scope = \"end_to_end\"",
            "scope = \"shared_provider\"\nprovider = \"provider.required\"",
        )
    }

    fn rewrite_contract(
        root: &Path,
        relative: &str,
        from: &str,
        to: &str,
    ) -> Result<(), Box<dyn Error>> {
        let path = root.join(relative);
        let text = fs::read_to_string(&path)?;
        let rewritten = text.replace(from, to);
        if rewritten == text {
            return Err(format!("fixture transform {relative} did not apply").into());
        }
        fs::write(path, rewritten)?;
        Ok(())
    }

    /// Executes the real release ingress and asserts a non-authorizing outcome.
    fn assert_non_authorizing(root: &Path, name: &str) -> Result<(), Box<dyn Error>> {
        let execution = execute_with_authority(
            release_invocation(name)?,
            root,
            "2026-08-08T12:00:00Z".parse()?,
            &synthetic_release_authority(root)?,
        )?;
        let status = execution.payload.json["result"]["status"].as_str();
        assert_ne!(status, Some("pass"), "{}", execution.payload.json);
        assert_ne!(status, Some("conditional"), "{}", execution.payload.json);
        assert_ne!(execution.exit_code, 0, "{}", execution.payload.json);
        Ok(())
    }

    /// Returns the participating non-target (provider/target-set) coordinates of
    /// the prepared fixture, proving the denominator was preserved rather than
    /// silently deleted.
    fn non_target_keys(root: &Path) -> Result<Vec<eqm_engine::ObligationKey>, Box<dyn Error>> {
        let request =
            SessionRequest::new(Default::default(), crate::cli::CommandName::ReleaseCheck);
        let session = prepare(&request, root)?;
        let authority = synthetic_release_authority(root)?;
        let input = evaluation::selection_request(
            Some("consumer.critical_flow@1"),
            &["audience.default@1=region:us".to_owned()],
        )?;
        let prepared = eqm_application::prepare_protected_obligations(
            session.finalized(),
            eqm_engine::EvaluationMode::Release,
            &input,
            Some(&authority),
            None,
        )?;
        let web = TargetId::new("web")?;
        Ok(prepared
            .universe()
            .coordinates()
            .iter()
            .filter(|key| {
                key.subject.participates(&web) && !matches!(key.subject, ScopeSubject::Target(_))
            })
            .cloned()
            .collect())
    }

    fn seal_field(value: &mut Value, field: &str) -> Result<String, Box<dyn Error>> {
        let digest =
            Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&*value)?).to_string();
        value
            .as_object_mut()
            .ok_or("object")?
            .insert(field.to_owned(), Value::String(digest.clone()));
        Ok(digest)
    }

    fn seal_evidence(value: &mut Value) -> Result<String, Box<dyn Error>> {
        let digest =
            Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&*value)?).to_string();
        let object = value.as_object_mut().ok_or("object")?;
        object.insert("id".to_owned(), Value::String(digest.clone()));
        object.insert("result_digest".to_owned(), Value::String(digest.clone()));
        Ok(digest)
    }

    fn copy_fixture(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            if entry.file_name() == "GIT_HEAD.fixture" || entry.file_name() == "goldens" {
                continue;
            }
            let name = if entry.file_name() == "eqm.toml.fixture" {
                "eqm.toml".into()
            } else {
                entry.file_name()
            };
            let target = destination.join(name);
            if entry.file_type()?.is_dir() {
                copy_fixture(&entry.path(), &target)?;
            } else {
                fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }

    fn git(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
        if Command::new("git")
            .args(arguments)
            .current_dir(root)
            .env("GIT_AUTHOR_DATE", "2026-08-08T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-08-08T00:00:00Z")
            .status()?
            .success()
        {
            Ok(())
        } else {
            Err("Git fixture command failed".into())
        }
    }

    #[cfg(unix)]
    fn fixture_git(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
        if Command::new("git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(arguments)
            .current_dir(root)
            .env("GIT_AUTHOR_DATE", "2026-08-08T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-08-08T00:00:00Z")
            .status()?
            .success()
        {
            Ok(())
        } else {
            Err("Git fixture command failed".into())
        }
    }

    #[cfg(unix)]
    fn add_fixture_submodule(
        parent: &Path,
        source: &Path,
        name: &str,
    ) -> Result<(), Box<dyn Error>> {
        let source = source.to_str().ok_or("submodule source path")?;
        fixture_git(
            parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source,
                name,
            ],
        )?;
        fixture_git(parent, &["commit", "-qm", &format!("add submodule {name}")])?;
        Ok(())
    }
}
