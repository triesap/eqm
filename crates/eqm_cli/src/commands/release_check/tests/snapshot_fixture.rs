//! Synthetic protected inputs for the release and matrix command paths.

use super::FixtureVerifier;
use eqm_application::acquisition::{AcquisitionBackend, dispatch_acquisition};
use eqm_application::evaluation::{
    AdmittedFacetRequest, FrozenVerificationReports, HistoricalReplayRequest,
    recheck_historical_decision_receipt, replay_historical_decision,
};
use eqm_application::release::{
    PreparedReleaseCandidate, ReleasePhaseDecision, ReleaseSnapshot, ReleaseSnapshotInputs,
};
use eqm_application::session::PreparedSession;
use eqm_application::storage::sqlite::{
    ArchivedDecision, FreezeEvaluationRequest, FrozenSupportingInput, FrozenVerificationInput,
    ReadOnlyEvidenceIndex, StoreEvidenceIndex, SupportingRecordExpectation,
};
use eqm_application::storage::{
    StoreLocation, StoreRoots, initialize_store_roots, install_staged_evidence_object,
    stage_evidence_object,
};
use eqm_application::trust::{SignerAuthorization, verification_subject_digest};
use eqm_application::{
    AdapterVerification, AdmittedEvidenceDelivery, CompleteEvidenceDelivery,
    PreparedObligationIdentities, PreparedObligations, VerificationCoordinates,
    VerificationMaterial, VerificationMaterialRole, VerificationOriginals, VerificationPolicy,
    VerificationReport, VerificationRequest, admit_evidence_bytes, verify_protected_input,
};
use eqm_domain::{
    AttemptId, ContractDigest, DurationMillis, EvidenceExecution, EvidenceKind, EvidenceLineage,
    EvidenceLineageParts, EvidenceScopeSubject, EvidenceSubject, ExpectedLineageAuthority,
    ExpectedSelectionManifest, ExpectedSelectionSource, Extensions, OccurrenceId,
    PolicySelectionDigest, PositiveCount, ProfileSelection, RawObjectDigest, ReleaseRecord,
    RepoPath, Revision, RunId, RunnerBackend, RunnerDefinition, RunnerDigest, RunnerId,
    RunnerLimits, RunnerProgram, SelectorText, Sha256Digest, TargetConfigurationDigest, TargetId,
    TrustLevel, UtcInstant,
};
use eqm_engine::{
    CampaignPolicy, CompleteCoverageExpectation, CoverageExpectation, ExpectedSelectionMap,
    FinalizedWorkspaceGraph, ObligationKey, ReleaseSubject, ScopeSubject, VerificationBinding,
    VerificationCheck, VerificationDimension, VerificationObject, VerificationReason,
    VerificationStatus,
};
use eqm_protocol::{
    AdmittedEvidenceV2, AttemptV2Dto, CanonicalInstant, CanonicalSet, CheckedEvidenceResultV2,
    CheckedReleaseEvaluationContextV2, CheckedSubjectManifestV2, CountsV2Dto,
    EVIDENCE_RESULT_SCHEMA_V2, EvidenceAdmissionContext, EvidencePayloadV2Dto, EvidenceResultV2Dto,
    EvidenceSubjectV2Dto, ExecutionPayloadV2Dto, ExpectedSubjectAxis, ExpectedSubjectConfiguration,
    ExpectedSubjectContext, ProfileValueV2Dto, RuntimeFactsDto, SUBJECT_MANIFEST_SCHEMA_V2,
    ScopeSubjectV2Dto, SubjectMatchMode, WireUint,
};
use eqm_runner::{
    CancellationToken, ExecutionOutcome, InvocationBindings, LocalExecutionContext, ResolvedRunner,
    RunnerResolutionAuthority, resolve_runner,
};
use serde_json::{Value, json};
use sigstore_verify::crypto::{KeyPair, VerificationKey};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::io::Write;
use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::rc::Rc;

#[derive(Clone)]
pub(super) struct SignerFixture {
    pub policy: VerificationPolicy,
    pub evidence: SignerAuthorization,
    pub release: SignerAuthorization,
    pub runtime: SignerAuthorization,
    pub roots: Vec<u8>,
    pub signature: &'static [u8],
    pub revocation: Vec<u8>,
    pub signing: Option<Rc<FixtureSigning>>,
}

pub(super) struct FixtureSigning {
    key: KeyPair,
    signatures: RefCell<BTreeMap<Sha256Digest, Vec<u8>>>,
}

impl FixtureSigning {
    fn signature(&self, bytes: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
        use std::collections::btree_map::Entry;

        let digest = Sha256Digest::hash_content(bytes);
        let mut issued = self.signatures.borrow_mut();
        Ok(match issued.entry(digest) {
            Entry::Vacant(entry) => entry.insert(self.key.sign(bytes)?.as_bytes().to_vec()),
            Entry::Occupied(entry) => entry.into_mut(),
        }
        .clone())
    }
}

struct FixtureWorker {
    _directory: tempfile::TempDir,
    runner: ResolvedRunner,
    context: LocalExecutionContext,
}

impl FixtureWorker {
    fn new() -> Result<Self, Box<dyn Error>> {
        // The fixture producer releases only the staged synthetic original.
        const PROGRAM: &[u8] = b"#!/bin/sh\nexec /bin/cat ./delivery.json\n";
        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        let program = RepoPath::new("fixture-producer")?;
        let executable = root.join(program.as_str());
        fs::write(&executable, PROGRAM)?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        let id = RunnerId::new("runner.fixture")?;
        let revision = Revision::new(1)?;
        let timeout = DurationMillis::new(10_000)?;
        let output = PositiveCount::new(1024 * 1024)?;
        let definition = RunnerDefinition::new(
            id.clone(),
            revision,
            vec!["owner://team/release_review".parse()?],
            RunnerBackend::Local,
            RunnerProgram::Repository(program.clone()),
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            RunnerLimits::new(timeout, output, None)?,
            Vec::new(),
            Extensions::default(),
        )?;
        let runner = resolve_runner(
            &definition,
            &RunnerResolutionAuthority {
                id,
                revision,
                backends: BTreeSet::from([RunnerBackend::Local]),
                repository_programs: BTreeMap::from([(
                    program,
                    Sha256Digest::hash_content(PROGRAM),
                )]),
                backend_guarantees: BTreeMap::new(),
                maximum_timeout: timeout,
                maximum_output_bytes: output,
                maximum_concurrency: PositiveCount::new(1)?,
            },
        )?;
        Ok(Self {
            _directory: directory,
            runner,
            context: LocalExecutionContext {
                workspace_root: root,
                trusted_path: "".into(),
                secrets: BTreeMap::new(),
                cancellation: CancellationToken::default(),
            },
        })
    }

    fn acquire(&self, original: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
        let root = &self.context.workspace_root;
        fs::write(root.join("delivery.json"), original)?;
        let bindings = InvocationBindings::new(root.clone(), "{}", root.join("unused-output"))?;
        let execution = dispatch_acquisition(
            &self.runner,
            &bindings,
            AcquisitionBackend::Local {
                context: &self.context,
                locked_program: None,
            },
        )?;
        assert_eq!(execution.outcome, ExecutionOutcome::Succeeded);
        assert!(!execution.output_truncated);
        assert_eq!(execution.stdout, original);
        Ok(execution.stdout)
    }
}

pub(super) struct SnapshotSeed<'a> {
    pub root: &'a Path,
    pub graph: &'a FinalizedWorkspaceGraph,
    pub record: &'a ReleaseRecord,
    pub release_bytes: Vec<u8>,
    pub runtime_digest: Sha256Digest,
    pub runtime_bytes: Vec<u8>,
    pub subject: EvidenceSubject,
    pub signer: SignerFixture,
    pub selections: &'a ExpectedSelectionMap,
    pub now: UtcInstant,
}

pub(super) struct SnapshotFixture {
    evaluator: Sha256Digest,
    now: UtcInstant,
    subject: EvidenceSubject,
    release: ReleaseSubject,
    release_digest: Sha256Digest,
    release_bytes: Vec<u8>,
    runtime_digest: Sha256Digest,
    runtime_bytes: Vec<u8>,
    subject_manifest: (RawObjectDigest, eqm_domain::SubjectManifestDigest),
    subject_context: ExpectedSubjectContext,
    signer: SignerFixture,
    readiness_peer: Option<ReadinessPeer>,
    originals: BTreeMap<ExpectedSelectionSource, AdmittedEvidenceV2>,
    expectations: BTreeMap<ObligationKey, Vec<CompleteCoverageExpectation>>,
    campaigns: Vec<CampaignPolicy>,
    pub receipts: BTreeMap<VerificationBinding, RawObjectDigest>,
    required: BTreeMap<ObligationKey, BTreeSet<VerificationBinding>>,
    signatures: BTreeMap<Sha256Digest, Vec<u8>>,
    tampered_payload: Option<Sha256Digest>,
}

#[derive(Clone)]
struct ReadinessPeer {
    target: TargetId,
    configuration: TargetConfigurationDigest,
    subject: EvidenceSubject,
    signer: SignerAuthorization,
}

#[derive(Clone, Copy)]
pub(super) enum SnapshotPhase<'a> {
    Legacy,
    Readiness,
    TamperedReadiness,
    Deployed(&'a CheckedReleaseEvaluationContextV2),
}

impl SnapshotPhase<'_> {
    fn is_readiness(self) -> bool {
        matches!(self, Self::Readiness | Self::TamperedReadiness)
    }
}

impl SnapshotFixture {
    pub(super) fn seed(
        seed: SnapshotSeed<'_>,
        prepared: &PreparedObligations<'_>,
        identities: &PreparedObligationIdentities,
        verifier: &FixtureVerifier,
        evidence_at: UtcInstant,
    ) -> Result<Self, Box<dyn Error>> {
        Self::seed_phase(
            seed,
            prepared,
            identities,
            verifier,
            SnapshotPhase::Legacy,
            evidence_at,
            None,
        )
    }

    pub(super) fn add_readiness_peer(
        &mut self,
        session: &PreparedSession,
        target: &TargetId,
    ) -> Result<(), Box<dyn Error>> {
        if target == &self.release.target || self.readiness_peer.is_some() {
            return Err("fixture readiness peer must be distinct and selected once".into());
        }
        let configuration =
            eqm_application::prepare_target_configuration(session, target)?.digest();
        let subject = EvidenceSubject::new(
            self.subject.repository().clone(),
            self.subject.repository_id_digest(),
            EvidenceScopeSubject::Target(target.clone()),
            self.subject.source_commit().clone(),
            Some(SelectorText::new(format!("fixture-{target}-build"))?),
            Some(Sha256Digest::hash_content(target.as_str().as_bytes())),
            configuration.as_digest(),
        );
        let signer = SignerAuthorization {
            scope: subject.scope().clone(),
            ..self.signer.evidence.clone()
        };
        self.signer
            .policy
            .subjects
            .insert(verification_subject_digest(&subject, None)?);
        self.signer
            .policy
            .additional_signer_authorizations
            .insert(signer.digest()?);
        self.readiness_peer = Some(ReadinessPeer {
            target: target.clone(),
            configuration,
            subject,
            signer,
        });
        Ok(())
    }

    pub(super) fn enable_test_signatures(
        &mut self,
        verifier: &FixtureVerifier,
    ) -> Result<(), Box<dyn Error>> {
        let key = KeyPair::generate_ecdsa_p256()?;
        let public_key = VerificationKey::from_spki(&key.public_key_der()?)?;
        let previous = Sha256Digest::hash_content(&self.signer.roots);
        let previous_revocation = Sha256Digest::hash_content(&self.signer.revocation);
        self.signer.roots = public_key.as_bytes().to_vec();
        let selected = Sha256Digest::hash_content(&self.signer.roots);
        self.signer.revocation = serde_json::to_vec(&json!({
            "trustRoot": selected.to_string(),
            "signer": self.signer.evidence.credential_digest().to_string(),
            "revoked": false,
        }))?;
        let revocation = Sha256Digest::hash_content(&self.signer.revocation);
        let policy = &mut self.signer.policy;
        let validity = &mut policy
            .eligibility
            .as_mut()
            .ok_or("fixture eligibility")?
            .material_validity;
        for (previous, selected, role) in [
            (previous, selected, VerificationMaterialRole::TrustRoots),
            (
                previous_revocation,
                revocation,
                VerificationMaterialRole::Revocation,
            ),
        ] {
            assert_eq!(policy.required_material.remove(&previous), Some(role));
            policy.required_material.insert(selected, role);
            let interval = validity
                .remove(&previous)
                .ok_or("fixture material validity")?;
            validity.insert(selected, interval);
        }
        self.signer.signing = Some(Rc::new(FixtureSigning {
            key,
            signatures: RefCell::new(BTreeMap::new()),
        }));
        verifier.3.replace(Some(public_key));
        Ok(())
    }

    pub(super) fn seed_phase_from(
        &self,
        session: &PreparedSession,
        prepared: &PreparedObligations<'_>,
        identities: &PreparedObligationIdentities,
        verifier: &FixtureVerifier,
        phase: SnapshotPhase<'_>,
        evidence_at: UtcInstant,
    ) -> Result<Self, Box<dyn Error>> {
        let (_, record) = eqm_protocol::ReleaseRecordDto::decode(&self.release_bytes)?;
        Self::seed_phase(
            SnapshotSeed {
                root: session.repository_root(),
                graph: session.finalized(),
                record: &record,
                release_bytes: self.release_bytes.clone(),
                runtime_digest: self.runtime_digest,
                runtime_bytes: self.runtime_bytes.clone(),
                subject: self.subject.clone(),
                signer: self.signer.clone(),
                selections: identities
                    .universe()
                    .expected_selections()
                    .ok_or("phase selections")?,
                now: session.evaluation_time(),
            },
            prepared,
            identities,
            verifier,
            phase,
            evidence_at,
            self.readiness_peer.as_ref(),
        )
    }

    fn seed_phase(
        seed: SnapshotSeed<'_>,
        prepared: &PreparedObligations<'_>,
        identities: &PreparedObligationIdentities,
        verifier: &FixtureVerifier,
        phase: SnapshotPhase<'_>,
        evidence_at: UtcInstant,
        readiness_peer: Option<&ReadinessPeer>,
    ) -> Result<Self, Box<dyn Error>> {
        if readiness_peer.is_some() && !phase.is_readiness() {
            return Err("fixture peer is scoped to candidate readiness".into());
        }
        let target = seed
            .graph
            .graph()
            .targets()
            .get(seed.record.target())
            .ok_or("fixture target configuration")?;
        let target_configuration =
            eqm_manifest::canonicalize_target_configuration_v2(target)?.digest();
        if target_configuration.as_digest() != seed.subject.target_configuration_digest() {
            return Err("fixture subject differs from the canonical target configuration".into());
        }
        let runtime_current = if phase.is_readiness() {
            false
        } else {
            let runtime = RuntimeFactsDto::from_exact_json(&seed.runtime_bytes)?;
            (runtime.observed_at.parse::<UtcInstant>()?
                ..runtime.expires_at.parse::<UtcInstant>()?)
                .contains(&seed.now)
        };
        let store = initialize_store_roots(StoreLocation::Development {
            repository: seed.root,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let (subject_bytes, subject_context) = subject_manifest(
            &seed.subject,
            target_configuration,
            !matches!(phase, SnapshotPhase::Legacy),
            readiness_peer,
        )?;
        let manifest_digest = CheckedSubjectManifestV2::from_bytes(&subject_bytes)?.digest();
        let subject_raw = retain(&store, &subject_bytes, |installed| {
            index.commit_supporting_original(
                installed,
                &SupportingRecordExpectation::SubjectManifest {
                    digest: manifest_digest,
                    context: &subject_context,
                    mode: SubjectMatchMode::Completeness,
                },
            )?;
            Ok(())
        })?;
        let mut fixture = Self {
            evaluator: identities.evaluator_receipt().ok_or("fixture evaluator")?,
            now: seed.now,
            subject: seed.subject,
            release: ReleaseSubject::from(seed.record),
            release_digest: seed.record.record_digest(),
            release_bytes: seed.release_bytes,
            runtime_digest: seed.runtime_digest,
            runtime_bytes: seed.runtime_bytes,
            subject_manifest: (subject_raw, manifest_digest),
            subject_context,
            signer: seed.signer,
            readiness_peer: readiness_peer.cloned(),
            originals: BTreeMap::new(),
            expectations: BTreeMap::new(),
            campaigns: Vec::new(),
            receipts: BTreeMap::new(),
            required: BTreeMap::new(),
            signatures: BTreeMap::new(),
            tampered_payload: None,
        };
        for (input, original) in fixture.supporting(phase).into_iter().zip([
            fixture.release_bytes.as_slice(),
            fixture.runtime_bytes.as_slice(),
        ]) {
            retain(&store, original, |installed| {
                index.commit_supporting_original(installed, &input.expected)?;
                Ok(())
            })?;
        }
        fixture.prepare_deliveries(
            seed.graph,
            identities,
            seed.selections,
            target_configuration,
            phase,
            evidence_at,
        )?;
        if fixture.expectations.is_empty() {
            return Err("fixture selected no release coordinates".into());
        }
        fixture.prepare_signatures(phase)?;
        for admitted in fixture.originals.values() {
            retain(&store, admitted.raw_bytes(), |installed| {
                index.commit_original(installed, admitted)?;
                Ok(())
            })?;
        }
        let mut receipts = BTreeMap::new();
        for (key, bindings) in &fixture.required {
            for binding in bindings {
                if !runtime_current && matches!(binding.object, VerificationObject::Runtime(_)) {
                    continue;
                }
                let (request, report) =
                    fixture.check(prepared, identities, verifier, key, binding)?;
                let receipt = index.commit_checked_verification(&request, &report)?;
                receipts.insert(binding.clone(), receipt);
            }
        }
        fixture.receipts = receipts;
        Ok(fixture)
    }

    pub(super) fn manifest_digest(&self) -> eqm_domain::SubjectManifestDigest {
        self.subject_manifest.1
    }

    pub(super) fn phase_manifest_digest(
        &self,
        configuration: TargetConfigurationDigest,
    ) -> Result<eqm_domain::SubjectManifestDigest, Box<dyn Error>> {
        let (bytes, _) = subject_manifest(
            &self.subject,
            configuration,
            true,
            self.readiness_peer.as_ref(),
        )?;
        Ok(CheckedSubjectManifestV2::from_bytes(&bytes)?.digest())
    }

    pub(super) fn matched_subjects(
        &self,
        checked: &CheckedSubjectManifestV2,
    ) -> Result<eqm_domain::SubjectManifest, eqm_protocol::SubjectMatchError> {
        eqm_protocol::match_subjects(
            checked,
            &self.subject_context,
            SubjectMatchMode::Completeness,
        )
    }

    pub(super) fn retained_release_expectation(
        &self,
    ) -> Result<eqm_application::authority::ProtectedReleaseExpectation, Box<dyn Error>> {
        let (_, record) = eqm_protocol::ReleaseRecordDto::decode(&self.release_bytes)?;
        Ok(eqm_application::authority::ProtectedReleaseExpectation {
            record,
            subject_manifest: self.manifest_digest(),
        })
    }

    pub(super) fn subjects(&self) -> FrozenSupportingInput<'_> {
        FrozenSupportingInput {
            raw: self.subject_manifest.0,
            expected: SupportingRecordExpectation::SubjectManifest {
                digest: self.subject_manifest.1,
                context: &self.subject_context,
                mode: SubjectMatchMode::Completeness,
            },
        }
    }

    pub(super) fn trust_configuration(
        &self,
    ) -> Result<eqm_domain::TrustConfigurationDigest, Box<dyn Error>> {
        Ok(self.signer.policy.digest()?)
    }

    pub(super) fn retain_reencoded_supporting(
        &self,
        root: &Path,
    ) -> Result<Vec<RawObjectDigest>, Box<dyn Error>> {
        let store = initialize_store_roots(StoreLocation::Development { repository: root })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        self.supporting(SnapshotPhase::Legacy)
            .into_iter()
            .zip([&self.release_bytes, &self.runtime_bytes])
            .map(|(input, original)| {
                let reencoded =
                    serde_json::to_vec_pretty(&serde_json::from_slice::<Value>(original)?)?;
                let digest = retain(&store, &reencoded, |installed| {
                    index.commit_supporting_original(installed, &input.expected)?;
                    Ok(())
                })?;
                assert_ne!(digest, input.raw);
                Ok(digest)
            })
            .collect()
    }

    pub(super) fn supporting<'a>(
        &'a self,
        phase: SnapshotPhase<'a>,
    ) -> Vec<FrozenSupportingInput<'a>> {
        let release = match phase {
            SnapshotPhase::Legacy => SupportingRecordExpectation::Release {
                subject: &self.release,
                digest: self.release_digest,
            },
            SnapshotPhase::Readiness | SnapshotPhase::TamperedReadiness => return Vec::new(),
            SnapshotPhase::Deployed(phase) => SupportingRecordExpectation::ReleaseForPhase {
                subject: &self.release,
                digest: self.release_digest,
                phase,
            },
        };
        vec![
            FrozenSupportingInput {
                raw: RawObjectDigest::hash_content(&self.release_bytes),
                expected: release,
            },
            FrozenSupportingInput {
                raw: RawObjectDigest::hash_content(&self.runtime_bytes),
                expected: SupportingRecordExpectation::RuntimeV1 {
                    subject: &self.subject,
                    digest: self.runtime_digest,
                },
            },
        ]
    }

    fn prepare_deliveries(
        &mut self,
        graph: &FinalizedWorkspaceGraph,
        identities: &PreparedObligationIdentities,
        selections: &ExpectedSelectionMap,
        target_configuration: TargetConfigurationDigest,
        phase: SnapshotPhase<'_>,
        evidence_at: UtcInstant,
    ) -> Result<(), Box<dyn Error>> {
        let trust_configuration = self.signer.policy.digest()?;
        let contract = eqm_manifest::canonicalize_contract_v2(graph.graph())?.digest();
        let contract_pin = contract.to_string();
        let profiles = selected_profiles(identities)?;
        let profile_values = CanonicalSet::from_members(
            profiles
                .values()
                .flat_map(|profile| {
                    profile
                        .values()
                        .iter()
                        .map(|(dimension, value)| ProfileValueV2Dto {
                            profile: profile.profile().to_string(),
                            revision: WireUint::new(profile.revision().get()),
                            dimension: dimension.to_string(),
                            value: value.to_string(),
                        })
                })
                .collect(),
        )?;
        let worker = self
            .signer
            .signing
            .as_ref()
            .map(|_| FixtureWorker::new())
            .transpose()?;
        for (key, identity) in identities.identities() {
            let Some(expected) = selections.get(key) else {
                continue;
            };
            let [selection] = expected.as_slice() else {
                return Err("fixture expects one selection per available coordinate".into());
            };
            let (subject, target, configuration) = self.readiness_peer.as_ref()
                .filter(|peer| matches!(&key.subject, ScopeSubject::Target(target) if target == &peer.target))
                .map_or((&self.subject, &self.release.target, target_configuration), |peer| {
                    (&peer.subject, &peer.target, peer.configuration)
                });
            let source = selection.source();
            let projected: Value = serde_json::from_slice(identity.bytes())?;
            assert_eq!(
                projected["contract_digest"].as_str(),
                Some(contract_pin.as_str())
            );
            let policy = PolicySelectionDigest::hash_content(&serde_json_canonicalizer::to_vec(
                projected
                    .get("policy_selection")
                    .ok_or("fixture canonical policy")?,
            )?);
            let test_worker = worker
                .as_ref()
                .filter(|_| selection.kind() == EvidenceKind::Test);
            let runner = (selection.kind() == EvidenceKind::Test).then(|| {
                test_worker.map_or_else(
                    || RunnerDigest::hash_content(b"synthetic protected release fixture runner"),
                    |worker| worker.runner.identity_v2(),
                )
            });
            let structural = CoverageExpectation {
                evidence_spec_id: source.specification.clone(),
                evidence_spec_digest: source.specification_digest.as_digest(),
                requirement: key.requirement.clone(),
                facet: key.facet,
                subject: subject.clone(),
                target: target.clone(),
                unit: key.unit.clone(),
                kind: selection.kind(),
                contract_digest: contract.as_digest(),
                binding_digest: source.binding_digest.as_digest(),
                policy_digest: policy.as_digest(),
                runner_digest: runner.map(RunnerDigest::as_digest),
                adapter_digest: None,
                runtime_facts_digest: (!phase.is_readiness()).then_some(self.runtime_digest),
                profiles: profiles.clone(),
                release_record_digest: (!phase.is_readiness()).then_some(self.release_digest),
            };
            let expected = CompleteCoverageExpectation {
                structural,
                coordinate: key.clone(),
                identity: identity.digest(),
                selection: selection.clone(),
                subjects: None,
            };
            let specification = graph
                .graph()
                .bindings()
                .get(&source.binding)
                .and_then(|binding| {
                    binding
                        .evidence()
                        .values()
                        .find(|spec| spec.id() == &source.specification)
                })
                .ok_or("fixture selected specification")?;
            let original = match self.originals.entry(source.clone()) {
                std::collections::btree_map::Entry::Occupied(original) => original.into_mut(),
                std::collections::btree_map::Entry::Vacant(slot) => {
                    let run = RunId::new(format!("run.release.spec{}", self.expectations.len()))?;
                    slot.insert(admit_fixture_result(EvidenceSeed {
                        expected: &expected,
                        facets: specification.facets(),
                        requirements: specification.requirements(),
                        profiles: &profile_values,
                        producer: &self.signer.policy.producer,
                        contract,
                        policy,
                        target_configuration: configuration,
                        runner,
                        run,
                        now: evidence_at,
                        signing: self.signer.signing.as_deref(),
                        worker: test_worker,
                    })?)
                }
            };
            let deployment = (!phase.is_readiness()).then_some([
                VerificationObject::Release(self.release_digest),
                VerificationObject::Runtime(self.runtime_digest),
            ]);
            let bindings =
                std::iter::once(VerificationObject::Evidence(original.semantic_identity()))
                    .chain(deployment.into_iter().flatten())
                    .map(|object| VerificationBinding {
                        object,
                        obligation: identity.digest(),
                        subject: subject.clone(),
                        grouped_subjects: None,
                        trust_configuration,
                        evaluated_at: self.now,
                    });
            self.required.insert(key.clone(), bindings.collect());
            self.campaigns.push(CampaignPolicy {
                coordinate: key.clone(),
                identity: identity.digest(),
                origin: identities.universe().authority_origin(),
                plan: source.plan.clone(),
                eligible: BTreeSet::from([source.campaign.clone()]),
                supersessions: BTreeSet::new(),
            });
            self.expectations.insert(key.clone(), vec![expected]);
        }
        Ok(())
    }

    fn prepare_signatures(&mut self, phase: SnapshotPhase<'_>) -> Result<(), Box<dyn Error>> {
        let Some(signing) = &self.signer.signing else {
            assert!(!matches!(phase, SnapshotPhase::TamperedReadiness));
            return Ok(());
        };
        let evidence = self.originals.values().map(AdmittedEvidenceV2::raw_bytes);
        let deployment = (!phase.is_readiness())
            .then_some([self.release_bytes.as_slice(), self.runtime_bytes.as_slice()]);
        for bytes in evidence.chain(deployment.into_iter().flatten()) {
            let digest = Sha256Digest::hash_content(bytes);
            self.signatures.insert(digest, signing.signature(bytes)?);
        }
        if matches!(phase, SnapshotPhase::TamperedReadiness) {
            let mut entry = self
                .signatures
                .first_entry()
                .ok_or("signed readiness original")?;
            self.tampered_payload = Some(*entry.key());
            entry.insert(
                signing
                    .key
                    .sign(b"unrelated fixture original")?
                    .as_bytes()
                    .to_vec(),
            );
        }
        Ok(())
    }

    fn check<'a>(
        &'a self,
        prepared: &'a PreparedObligations<'a>,
        identities: &'a PreparedObligationIdentities,
        verifier: &FixtureVerifier,
        key: &'a ObligationKey,
        binding: &'a VerificationBinding,
    ) -> Result<(VerificationRequest<'a>, VerificationReport), Box<dyn Error>> {
        let expected = self.expectations[key]
            .first()
            .ok_or("fixture expectation")?;
        let target = &expected.structural.target;
        let coordinates = VerificationCoordinates {
            preparation: prepared,
            identities,
            coordinate: key,
            target,
            binding,
        };
        let policy = &self.signer.policy;
        let material = |payload: &[u8]| {
            let signature = self
                .signatures
                .get(&Sha256Digest::hash_content(payload))
                .map_or(self.signer.signature, Vec::as_slice);
            [
                (
                    self.signer.roots.as_slice(),
                    VerificationMaterialRole::TrustRoots,
                ),
                (
                    self.signer.revocation.as_slice(),
                    VerificationMaterialRole::Revocation,
                ),
                (signature, VerificationMaterialRole::Signature),
            ]
            .into_iter()
            .map(|(bytes, role)| {
                (
                    Sha256Digest::hash_content(bytes),
                    VerificationMaterial { role, bytes },
                )
            })
            .collect()
        };
        let originals = |payload| VerificationOriginals {
            payload,
            payload_digest: Sha256Digest::hash_content(payload),
            material: material(payload),
        };
        let (request, grant) = match binding.object {
            VerificationObject::Release(_) => (
                VerificationRequest::for_release_record(
                    originals(&self.release_bytes),
                    coordinates,
                    policy,
                    &self.release,
                )?,
                &self.signer.release,
            ),
            VerificationObject::Runtime(_) => (
                VerificationRequest::for_runtime(
                    originals(&self.runtime_bytes),
                    coordinates,
                    policy,
                )?,
                &self.signer.runtime,
            ),
            VerificationObject::Evidence(id) => {
                let original = &self.originals[expected.selection.source()];
                assert_eq!(original.semantic_identity(), id);
                let grant = self
                    .readiness_peer
                    .as_ref()
                    .filter(|peer| &peer.target == target)
                    .map_or(&self.signer.evidence, |peer| &peer.signer);
                (
                    VerificationRequest::for_evidence(
                        original,
                        material(original.raw_bytes()),
                        coordinates,
                        policy,
                    )?,
                    grant,
                )
            }
            _ => return Err("fixture cannot verify this object family".into()),
        };
        let request = request.with_signer_authorization(grant)?;
        self.configure_verifier(verifier, key, &request)?;
        let report = verify_protected_input(&request, verifier, binding.evaluated_at)?;
        if self.tampered_payload == Some(request.originals().payload_digest) {
            assert_eq!(report.effective_trust(), None);
            assert_eq!(report.assessment().status(), VerificationStatus::Unknown);
            let reasons = report.assessment().reasons();
            assert!(reasons.contains(&VerificationReason::RejectedDimension(
                VerificationDimension::Signature,
            )));
            assert!(reasons.contains(&VerificationReason::MissingDimension(
                VerificationDimension::TemporalEligibility,
            )));
        } else {
            assert_eq!(
                report.effective_trust(),
                Some(TrustLevel::SignedCi),
                "{:?}",
                report.assessment()
            );
        }
        Ok((request, report))
    }

    fn configure_verifier(
        &self,
        verifier: &FixtureVerifier,
        key: &ObligationKey,
        request: &VerificationRequest<'_>,
    ) -> Result<(), Box<dyn Error>> {
        let grant = request
            .signer_authorization()
            .ok_or("fixture signer grant")?;
        let policy = &self.signer.policy;
        let selection =
            eqm_manifest::canonicalize_expected_selection_v2(&self.expectations[key][0].selection)?
                .digest();
        verifier.1.replace(Some(AdapterVerification {
            request: request.identity(),
            checks: VerificationDimension::ALL
                .into_iter()
                .map(|dimension| (dimension, VerificationCheck::Passed))
                .collect(),
            authenticated_signing_times: BTreeSet::from([request.binding().evaluated_at]),
            signer: Some(grant.signer.clone()),
            signer_identity_kind: Some(grant.identity_kind),
            issuer: Some(grant.issuer.clone()),
            signer_authorization: Some(grant.digest()?),
            builder: Some(policy.builder.clone()),
            builder_parameters: policy.builder_parameters.clone(),
            producer: Some(policy.producer.clone()),
            subject: Some(request.binding().subject.clone()),
            grouped_subject: None,
            selection: Some(selection),
            material: Some(
                request
                    .originals()
                    .material
                    .iter()
                    .map(|(digest, value)| (*digest, value.role))
                    .collect(),
            ),
            effective_trust: Some(TrustLevel::SignedCi),
            source_content: None,
        }));
        Ok(())
    }

    pub(super) fn assert_phase_replay(
        &self,
        session: &PreparedSession,
        prepared: &PreparedObligations<'_>,
        identities: &PreparedObligationIdentities,
        verifier: &FixtureVerifier,
        supporting: &[FrozenSupportingInput<'_>],
        decision: &ReleasePhaseDecision,
    ) -> Result<ArchivedDecision, Box<dyn Error>> {
        let store = initialize_store_roots(StoreLocation::Development {
            repository: session.repository_root(),
        })?;
        let archived =
            StoreEvidenceIndex::open(&store)?.archive_release_phase(decision.digest(), decision)?;
        let store = session.evidence_store()?.ok_or("archived phase store")?;
        let mut reader = ReadOnlyEvidenceIndex::open(&store)?.ok_or("archived phase index")?;
        let opened = reader
            .read_decision_archive(
                archived.decision(),
                NonZeroUsize::new(2 * eqm_domain::MAX_RAW_EVIDENCE_BYTES)
                    .ok_or("archive read budget")?,
            )?
            .ok_or("archived phase decision")?;
        assert_eq!(opened.reference(), archived);
        assert_eq!(opened.decision().bytes(), decision.bytes());
        let coordinates: BTreeMap<_, _> = identities
            .identities()
            .iter()
            .map(|(key, identity)| (identity.digest(), key))
            .collect();
        self.with_inputs(
            prepared,
            identities,
            verifier,
            &BTreeSet::new(),
            supporting,
            |inputs| {
                let frozen = reader.freeze_archived_decision_inputs(&opened, inputs.capture)?;
                assert_eq!(frozen.supporting().len(), supporting.len());
                let receipts = inputs
                    .verification
                    .reports
                    .iter()
                    .map(|&(request, _)| {
                        let binding = request.binding();
                        let key = coordinates
                            .get(&binding.obligation)
                            .ok_or("archived obligation")?;
                        self.configure_verifier(verifier, key, request)?;
                        verifier
                            .2
                            .set(Some((request.identity(), binding.evaluated_at)));
                        Ok(recheck_historical_decision_receipt(
                            &opened, &frozen, request, verifier,
                        )?)
                    })
                    .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
                assert!(!receipts.is_empty());
                assert_eq!(receipts.len(), frozen.verification().len());
                let replay = replay_historical_decision(
                    &opened,
                    session.finalized(),
                    HistoricalReplayRequest {
                        frozen: &frozen,
                        facets: inputs.facets,
                        trust_configuration: self.trust_configuration()?,
                        receipts: &receipts,
                    },
                    &super::configured_baseline::evaluator_identity()?,
                )?;
                assert_eq!(replay.evaluated_at(), session.evaluation_time());
                assert_eq!(replay.decision(), decision.digest());
                assert_eq!(replay.bytes(), decision.bytes());
                Ok(Some(()))
            },
        )?
        .ok_or("phase replay fixture evaluator")?;
        Ok(opened)
    }

    pub(super) fn evaluate(
        &self,
        candidate: &PreparedReleaseCandidate<'_>,
        prepared: &PreparedObligations<'_>,
        identities: &PreparedObligationIdentities,
        verifier: &FixtureVerifier,
        extra_required: &BTreeSet<VerificationBinding>,
    ) -> Result<Option<ReleaseSnapshot>, Box<dyn Error>> {
        self.with_inputs(
            prepared,
            identities,
            verifier,
            extra_required,
            &self.supporting(SnapshotPhase::Legacy),
            |inputs| candidate.evaluate_snapshot(identities, inputs),
        )
    }

    pub(super) fn with_inputs<T>(
        &self,
        prepared: &PreparedObligations<'_>,
        identities: &PreparedObligationIdentities,
        verifier: &FixtureVerifier,
        extra_required: &BTreeSet<VerificationBinding>,
        supporting: &[FrozenSupportingInput<'_>],
        evaluate: impl FnOnce(ReleaseSnapshotInputs<'_>) -> Result<Option<T>, Box<dyn Error>>,
    ) -> Result<Option<T>, Box<dyn Error>> {
        if Some(self.evaluator) != identities.evaluator_receipt() {
            return Ok(None);
        }
        let mut required = self.required.clone();
        for (key, bindings) in &mut required {
            let obligation = identities.identities()[key].digest();
            bindings.extend(
                extra_required
                    .iter()
                    .filter(|binding| binding.obligation == obligation)
                    .cloned(),
            );
        }
        let mut reports = Vec::new();
        for (key, bindings) in &self.required {
            for binding in bindings {
                if let Some(&receipt) = self.receipts.get(binding) {
                    let (request, report) =
                        self.check(prepared, identities, verifier, key, binding)?;
                    reports.push((receipt, request, report));
                }
            }
        }
        let verification = reports
            .iter()
            .map(|(receipt, request, _)| {
                FrozenVerificationInput::for_checked_request(*receipt, request)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let reports = reports
            .iter()
            .map(|(_, request, report)| (request, report))
            .collect::<Vec<_>>();
        let provenance = SelectorText::new("fixture.protected.release")?;
        let deliveries: BTreeMap<_, _> = self
            .expectations
            .iter()
            .map(|(key, expected)| {
                let deliveries = expected
                    .iter()
                    .map(|expected| {
                        let source = expected.selection.source();
                        CompleteEvidenceDelivery {
                            delivery: AdmittedEvidenceDelivery {
                                admitted: &self.originals[source],
                                evidence_spec_id: &source.specification,
                                provenance: &provenance,
                            },
                            coordinate: Some(key),
                            identity: Some(expected.identity),
                            subjects: None,
                        }
                    })
                    .collect::<Vec<_>>();
                (key, deliveries)
            })
            .collect();
        let facets = identities
            .universe()
            .coordinates()
            .iter()
            .map(|key| {
                let facet = self
                    .expectations
                    .get(key)
                    .map(|expected| AdmittedFacetRequest {
                        expected,
                        deliveries: &deliveries[key],
                        campaign: self
                            .campaigns
                            .iter()
                            .find(|campaign| &campaign.coordinate == key),
                        references: None,
                    });
                (key.clone(), facet)
            })
            .collect();
        evaluate(ReleaseSnapshotInputs {
            capture: FreezeEvaluationRequest {
                identities,
                evaluator: prepared.evaluator_receipt(),
                campaigns: &self.campaigns,
                subjects: self.subjects(),
                supporting,
                verification: &verification,
                required_verification: &required,
                comparisons: &BTreeMap::new(),
                evaluated_at: self.now,
                references: NonZeroUsize::new(256).ok_or("fixture reference budget")?,
                bytes: NonZeroUsize::new(512 * 1024).ok_or("fixture byte budget")?,
            },
            facets,
            verification: FrozenVerificationReports {
                reports: &reports,
                future_skew: Some(eqm_domain::DurationMillis::ZERO),
            },
        })
    }
}

fn retain(
    store: &StoreRoots,
    bytes: &[u8],
    commit: impl FnOnce(
        &eqm_application::storage::InstalledEvidenceObject<'_>,
    ) -> Result<(), Box<dyn Error>>,
) -> Result<RawObjectDigest, Box<dyn Error>> {
    let mut file = tempfile::tempfile()?;
    file.write_all(bytes)?;
    let limit = NonZeroUsize::new(bytes.len()).ok_or("empty fixture original")?;
    let staged = stage_evidence_object(store, &file, limit)?;
    let installed = install_staged_evidence_object(&staged)?;
    commit(&installed)?;
    Ok(installed.digest())
}

fn subject_manifest(
    subject: &EvidenceSubject,
    configuration: TargetConfigurationDigest,
    repeated: bool,
    peer: Option<&ReadinessPeer>,
) -> Result<(Vec<u8>, ExpectedSubjectContext), Box<dyn Error>> {
    let EvidenceScopeSubject::Target(target) = subject.scope() else {
        return Err("fixture requires a direct target subject".into());
    };
    let mut assignments = vec![(OccurrenceId::new(target.as_str())?, subject, configuration)];
    if repeated {
        assignments.push((OccurrenceId::new("fixture_peer")?, subject, configuration));
    }
    if let Some(peer) = peer {
        assignments.push((
            OccurrenceId::new(peer.target.as_str())?,
            &peer.subject,
            peer.configuration,
        ));
    }
    let source_content = Sha256Digest::hash_content(b"fixture retained source content");
    let entries = CanonicalSet::from_members(
        assignments
            .iter()
            .map(|(occurrence, subject, configuration)| {
                let build = subject.build_id().ok_or("fixture build")?;
                let artifact = subject.artifact_digest().ok_or("fixture artifact")?;
                Ok(json!({
                    "occurrence": occurrence.as_str(),
                    "repository": subject.repository().as_str(),
                    "source_commit": subject.source_commit().as_str(),
                    "source_content_digest": source_content.to_string(),
                    "target_configuration_digest": configuration.to_string(),
                    "build_id": build.as_str(),
                    "artifact_digest": artifact.to_string(),
                }))
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?,
    )?;
    let bytes = serde_json::to_vec(&json!({
        "schema": SUBJECT_MANIFEST_SCHEMA_V2.to_string(),
        "id": "fixture.release.subjects",
        "revision": WireUint::new(1),
        "entries": entries,
    }))?;
    let context = ExpectedSubjectContext::new(assignments.into_iter().map(
        |(occurrence, subject, configuration)| {
            (
                occurrence,
                ExpectedSubjectAxis {
                    repository: subject.repository().clone(),
                    source_commit: subject.source_commit().clone(),
                    source_content_digest: Some(source_content),
                    configuration: ExpectedSubjectConfiguration::Target(configuration),
                    build_id: subject.build_id().cloned(),
                    artifact_digest: subject.artifact_digest(),
                },
            )
        },
    ))?;
    Ok((bytes, context))
}

pub(super) fn subject_manifest_digest(
    subject: &EvidenceSubject,
    configuration: TargetConfigurationDigest,
) -> Result<eqm_domain::SubjectManifestDigest, Box<dyn Error>> {
    let (bytes, _) = subject_manifest(subject, configuration, false, None)?;
    Ok(CheckedSubjectManifestV2::from_bytes(&bytes)?.digest())
}

fn selected_profiles(
    identities: &PreparedObligationIdentities,
) -> Result<BTreeMap<eqm_domain::ProfileId, ProfileSelection>, Box<dyn Error>> {
    identities
        .universe()
        .profiles()
        .iter()
        .map(|(id, profile)| {
            let values = profile
                .values()
                .iter()
                .map(|(dimension, value)| {
                    Ok((
                        dimension.clone(),
                        value.clone().ok_or("fixture profile must be exact")?,
                    ))
                })
                .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
            Ok((
                id.clone(),
                ProfileSelection::new(id.clone(), profile.revision(), values)?,
            ))
        })
        .collect()
}

struct EvidenceSeed<'a> {
    expected: &'a CompleteCoverageExpectation,
    facets: &'a BTreeSet<eqm_domain::Facet>,
    requirements: &'a BTreeSet<eqm_domain::FullRequirementId>,
    profiles: &'a CanonicalSet<ProfileValueV2Dto>,
    producer: &'a eqm_domain::ProducerRef,
    contract: ContractDigest,
    policy: PolicySelectionDigest,
    target_configuration: TargetConfigurationDigest,
    runner: Option<RunnerDigest>,
    run: RunId,
    now: UtcInstant,
    signing: Option<&'a FixtureSigning>,
    worker: Option<&'a FixtureWorker>,
}

fn admit_fixture_result(seed: EvidenceSeed<'_>) -> Result<AdmittedEvidenceV2, Box<dyn Error>> {
    let expected = &seed.expected.structural;
    let selection: &ExpectedSelectionManifest = &seed.expected.selection;
    let source = selection.source();
    let case = selection
        .selected()
        .first()
        .ok_or("fixture logical case")?
        .clone();
    assert_eq!(selection.selected().len(), 1);
    let attempt = AttemptId::new("attempt.release")?;
    let lineage = EvidenceLineage::from_parts(EvidenceLineageParts {
        plan: Some(source.plan.clone()),
        campaign: Some(source.campaign.clone()),
        run: Some(seed.run.clone()),
        logical_case: Some(case.clone()),
        attempt: Some(attempt.clone()),
    })?;
    let execution = EvidenceExecution::new(seed.run, case, vec![attempt])?;
    let subject = &expected.subject;
    let start = CanonicalInstant::new("2026-08-08T00:00:00Z".parse()?);
    let observed = CanonicalInstant::new(seed.now.to_string().parse()?);
    let payload = match (selection.kind(), selection.count_unit()) {
        (EvidenceKind::Test, eqm_domain::SelectionCountUnit::LogicalTestCase) => {
            EvidencePayloadV2Dto::Test {
                execution: ExecutionPayloadV2Dto {
                    attempts: vec![AttemptV2Dto {
                        number: WireUint::new(1),
                        outcome: "passed".to_owned(),
                        started_at: start,
                        finished_at: observed,
                        message: None,
                    }],
                    counts: CountsV2Dto {
                        selected: WireUint::new(1),
                        passed: WireUint::new(1),
                        failed: WireUint::new(0),
                        skipped: WireUint::new(0),
                        filtered: WireUint::new(0),
                        quarantined: WireUint::new(0),
                    },
                    started_at: start,
                    finished_at: observed,
                },
            }
        }
        (EvidenceKind::ManualReview, eqm_domain::SelectionCountUnit::ReviewSlot) => {
            EvidencePayloadV2Dto::ManualReview {
                outcome: "failed".to_owned(),
                reviewer: "owner://team/release_review".to_owned(),
                message: None,
            }
        }
        _ => return Err("unsupported evidence kind or count unit for the release fixture".into()),
    };
    let placeholder = Sha256Digest::hash_content(b"fixture provisional result").to_string();
    let mut dto = EvidenceResultV2Dto {
        schema: EVIDENCE_RESULT_SCHEMA_V2.to_string(),
        id: placeholder.clone(),
        result_digest: placeholder,
        subject: EvidenceSubjectV2Dto {
            repository: subject.repository().as_str().to_owned(),
            repository_id_digest: subject.repository_id_digest().to_string(),
            scope: ScopeSubjectV2Dto::Target {
                target: expected.target.to_string(),
            },
            source_commit: subject.source_commit().as_str().to_owned(),
            build_id: subject.build_id().map(ToString::to_string),
            artifact_digest: subject.artifact_digest().map(|value| value.to_string()),
            target_configuration_digest: subject.target_configuration_digest().to_string(),
        },
        target: expected.target.to_string(),
        unit: expected.unit.to_string(),
        requirements: CanonicalSet::from_members(
            seed.requirements.iter().map(ToString::to_string).collect(),
        )?,
        facets: CanonicalSet::from_members(seed.facets.iter().map(ToString::to_string).collect())?,
        kind: expected.kind.to_string(),
        evidence_spec_digest: expected.evidence_spec_digest.to_string(),
        contract_digest: expected.contract_digest.to_string(),
        binding_digest: expected.binding_digest.to_string(),
        policy_digest: expected.policy_digest.to_string(),
        runner_digest: expected.runner_digest.map(|value| value.to_string()),
        adapter_digest: None,
        runtime_facts_digest: expected.runtime_facts_digest.map(|value| value.to_string()),
        release_record_digest: expected
            .release_record_digest
            .map(|value| value.to_string()),
        profile_values: seed.profiles.clone(),
        producer: seed.producer.as_str().to_owned(),
        claimed_trust: "signed_ci".to_owned(),
        observed_at: observed,
        payload,
        attachments: CanonicalSet::empty(),
    };
    let provisional = CheckedEvidenceResultV2::from_bytes(&serde_json::to_vec(&dto)?)?;
    dto.id = provisional.semantic_identity().to_string();
    dto.result_digest.clone_from(&dto.id);
    let context = EvidenceAdmissionContext {
        subject: subject.clone(),
        target: expected.target.clone(),
        unit: expected.unit.clone(),
        requirement: expected.requirement.clone(),
        facets: seed.facets.clone(),
        kind: expected.kind,
        evidence_spec_digest: source.specification_digest,
        contract_digest: seed.contract,
        binding_digest: source.binding_digest,
        policy_digest: seed.policy,
        target_configuration_digest: seed.target_configuration,
        runner_digest: seed.runner,
        adapter_digest: None,
        runtime_facts_digest: expected.runtime_facts_digest,
        release_record_digest: expected.release_record_digest,
        profiles: expected.profiles.clone(),
        provider_targets: BTreeMap::new(),
        expected_lineage: ExpectedLineageAuthority::new(
            source.plan.clone(),
            source.campaign.clone(),
        ),
    };
    let mut bytes = serde_json::to_vec(&dto)?;
    if let Some(signing) = seed.signing {
        signing.signature(&bytes)?;
    }
    if let Some(worker) = seed.worker {
        bytes = worker.acquire(&bytes)?;
    }
    Ok(admit_evidence_bytes(
        &bytes, &lineage, &execution, &context,
    )?)
}
