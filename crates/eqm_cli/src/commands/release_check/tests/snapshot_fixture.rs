//! Synthetic protected inputs for the release and matrix command paths.

use super::FixtureVerifier;
use eqm_application::evaluation::{AdmittedFacetRequest, FrozenVerificationReports};
use eqm_application::release::{PreparedReleaseCandidate, ReleaseSnapshot, ReleaseSnapshotInputs};
use eqm_application::storage::sqlite::{
    FreezeEvaluationRequest, FrozenSupportingInput, FrozenVerificationInput, StoreEvidenceIndex,
    SupportingRecordExpectation,
};
use eqm_application::storage::{
    StoreLocation, StoreRoots, initialize_store_roots, install_staged_evidence_object,
    stage_evidence_object,
};
use eqm_application::trust::SignerAuthorization;
use eqm_application::{
    AdapterVerification, AdmittedEvidenceDelivery, CompleteEvidenceDelivery,
    PreparedObligationIdentities, PreparedObligations, VerificationCoordinates,
    VerificationMaterial, VerificationMaterialRole, VerificationOriginals, VerificationPolicy,
    VerificationReport, VerificationRequest, admit_evidence_bytes, verify_protected_input,
};
use eqm_domain::{
    AttemptId, ContractDigest, EvidenceExecution, EvidenceKind, EvidenceLineage,
    EvidenceLineageParts, EvidenceScopeSubject, EvidenceSubject, ExpectedLineageAuthority,
    ExpectedSelectionManifest, ExpectedSelectionSource, OccurrenceId, PolicySelectionDigest,
    ProfileSelection, RawObjectDigest, ReleaseRecord, RunId, RunnerDigest, SelectorText,
    Sha256Digest, TargetConfigurationDigest, TrustLevel, UtcInstant,
};
use eqm_engine::{
    CampaignPolicy, CompleteCoverageExpectation, CoverageExpectation, ExpectedSelectionMap,
    FinalizedWorkspaceGraph, ObligationKey, ReleaseSubject, VerificationBinding, VerificationCheck,
    VerificationDimension, VerificationObject,
};
use eqm_protocol::{
    AdmittedEvidenceV2, AttemptV2Dto, CanonicalInstant, CanonicalSet, CheckedEvidenceResultV2,
    CheckedSubjectManifestV2, CountsV2Dto, EVIDENCE_RESULT_SCHEMA_V2, EvidenceAdmissionContext,
    EvidencePayloadV2Dto, EvidenceResultV2Dto, EvidenceSubjectV2Dto, ExecutionPayloadV2Dto,
    ExpectedSubjectAxis, ExpectedSubjectConfiguration, ExpectedSubjectContext, ProfileValueV2Dto,
    RuntimeFactsDto, SUBJECT_MANIFEST_SCHEMA_V2, ScopeSubjectV2Dto, SubjectMatchMode, WireUint,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::Path;

pub(super) struct SignerFixture {
    pub policy: VerificationPolicy,
    pub evidence: SignerAuthorization,
    pub release: SignerAuthorization,
    pub runtime: SignerAuthorization,
    pub roots: &'static [u8],
    pub signature: &'static [u8],
    pub revocation: Vec<u8>,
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
    originals: BTreeMap<ExpectedSelectionSource, AdmittedEvidenceV2>,
    expectations: BTreeMap<ObligationKey, Vec<CompleteCoverageExpectation>>,
    campaigns: Vec<CampaignPolicy>,
    pub receipts: BTreeMap<VerificationBinding, RawObjectDigest>,
    required: BTreeMap<ObligationKey, BTreeSet<VerificationBinding>>,
}

impl SnapshotFixture {
    pub(super) fn seed(
        seed: SnapshotSeed<'_>,
        prepared: &PreparedObligations<'_>,
        identities: &PreparedObligationIdentities,
        verifier: &FixtureVerifier,
    ) -> Result<Self, Box<dyn Error>> {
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
        let runtime = RuntimeFactsDto::from_exact_json(&seed.runtime_bytes)?;
        let runtime_current = (runtime.observed_at.parse::<UtcInstant>()?
            ..runtime.expires_at.parse::<UtcInstant>()?)
            .contains(&seed.now);
        let store = initialize_store_roots(StoreLocation::Development {
            repository: seed.root,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let (subject_bytes, subject_context) =
            subject_manifest(&seed.subject, target_configuration)?;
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
            originals: BTreeMap::new(),
            expectations: BTreeMap::new(),
            campaigns: Vec::new(),
            receipts: BTreeMap::new(),
            required: BTreeMap::new(),
        };
        for (input, original) in fixture.supporting().into_iter().zip([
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
        )?;
        if fixture.expectations.is_empty() {
            return Err("fixture selected no release coordinates".into());
        }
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

    fn supporting(&self) -> [FrozenSupportingInput<'_>; 2] {
        [
            FrozenSupportingInput {
                raw: RawObjectDigest::hash_content(&self.release_bytes),
                expected: SupportingRecordExpectation::Release {
                    subject: &self.release,
                    digest: self.release_digest,
                },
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
        for (key, identity) in identities.identities() {
            let Some(expected) = selections.get(key) else {
                continue;
            };
            let [selection] = expected.as_slice() else {
                return Err("fixture expects one selection per available coordinate".into());
            };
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
            let runner = (selection.kind() == EvidenceKind::Test)
                .then(|| RunnerDigest::hash_content(b"synthetic protected release fixture runner"));
            let structural = CoverageExpectation {
                evidence_spec_id: source.specification.clone(),
                evidence_spec_digest: source.specification_digest.as_digest(),
                requirement: key.requirement.clone(),
                facet: key.facet,
                subject: self.subject.clone(),
                target: self.release.target.clone(),
                unit: key.unit.clone(),
                kind: selection.kind(),
                contract_digest: contract.as_digest(),
                binding_digest: source.binding_digest.as_digest(),
                policy_digest: policy.as_digest(),
                runner_digest: runner.map(RunnerDigest::as_digest),
                adapter_digest: None,
                runtime_facts_digest: Some(self.runtime_digest),
                profiles: profiles.clone(),
                release_record_digest: Some(self.release_digest),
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
                        target_configuration,
                        runner,
                        run,
                        now: self.now,
                    })?)
                }
            };
            let bindings = [
                VerificationObject::Release(self.release_digest),
                VerificationObject::Runtime(self.runtime_digest),
                VerificationObject::Evidence(original.semantic_identity()),
            ]
            .map(|object| VerificationBinding {
                object,
                obligation: identity.digest(),
                subject: self.subject.clone(),
                grouped_subjects: None,
                trust_configuration,
                evaluated_at: self.now,
            });
            self.required.insert(key.clone(), BTreeSet::from(bindings));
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

    fn check<'a>(
        &'a self,
        prepared: &'a PreparedObligations<'a>,
        identities: &'a PreparedObligationIdentities,
        verifier: &FixtureVerifier,
        key: &'a ObligationKey,
        binding: &'a VerificationBinding,
    ) -> Result<(VerificationRequest<'a>, VerificationReport), Box<dyn Error>> {
        let coordinates = VerificationCoordinates {
            preparation: prepared,
            identities,
            coordinate: key,
            target: &self.release.target,
            binding,
        };
        let policy = &self.signer.policy;
        let material = || {
            [
                (self.signer.roots, VerificationMaterialRole::TrustRoots),
                (
                    self.signer.revocation.as_slice(),
                    VerificationMaterialRole::Revocation,
                ),
                (self.signer.signature, VerificationMaterialRole::Signature),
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
            material: material(),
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
                let expected = self.expectations[key]
                    .first()
                    .ok_or("fixture expectation")?;
                let original = &self.originals[expected.selection.source()];
                assert_eq!(original.semantic_identity(), id);
                (
                    VerificationRequest::for_evidence(original, material(), coordinates, policy)?,
                    &self.signer.evidence,
                )
            }
            _ => return Err("fixture cannot verify this object family".into()),
        };
        let request = request.with_signer_authorization(grant)?;
        let selection =
            eqm_manifest::canonicalize_expected_selection_v2(&self.expectations[key][0].selection)?
                .digest();
        verifier.1.replace(Some(AdapterVerification {
            request: request.identity(),
            checks: VerificationDimension::ALL
                .into_iter()
                .map(|dimension| (dimension, VerificationCheck::Passed))
                .collect(),
            authenticated_signing_times: BTreeSet::from([binding.evaluated_at]),
            signer: Some(grant.signer.clone()),
            signer_identity_kind: Some(grant.identity_kind),
            issuer: Some(grant.issuer.clone()),
            signer_authorization: Some(grant.digest()?),
            builder: Some(policy.builder.clone()),
            builder_parameters: policy.builder_parameters.clone(),
            producer: Some(policy.producer.clone()),
            subject: Some(self.subject.clone()),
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
        let report = verify_protected_input(&request, verifier, binding.evaluated_at)?;
        assert_eq!(
            report.effective_trust(),
            Some(TrustLevel::SignedCi),
            "{:?}",
            report.assessment()
        );
        Ok((request, report))
    }

    pub(super) fn evaluate(
        &self,
        candidate: &PreparedReleaseCandidate<'_>,
        prepared: &PreparedObligations<'_>,
        identities: &PreparedObligationIdentities,
        verifier: &FixtureVerifier,
        extra_required: &BTreeSet<VerificationBinding>,
    ) -> Result<Option<ReleaseSnapshot>, Box<dyn Error>> {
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
        candidate.evaluate_snapshot(
            identities,
            ReleaseSnapshotInputs {
                capture: FreezeEvaluationRequest {
                    identities,
                    evaluator: prepared.evaluator_receipt(),
                    campaigns: &self.campaigns,
                    subjects: FrozenSupportingInput {
                        raw: self.subject_manifest.0,
                        expected: SupportingRecordExpectation::SubjectManifest {
                            digest: self.subject_manifest.1,
                            context: &self.subject_context,
                            mode: SubjectMatchMode::Completeness,
                        },
                    },
                    supporting: &self.supporting(),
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
            },
        )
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
) -> Result<(Vec<u8>, ExpectedSubjectContext), Box<dyn Error>> {
    let EvidenceScopeSubject::Target(target) = subject.scope() else {
        return Err("fixture requires a direct target subject".into());
    };
    let occurrence = OccurrenceId::new(target.as_str())?;
    let source_content = Sha256Digest::hash_content(b"fixture retained source content");
    let bytes = serde_json::to_vec(&json!({
        "schema": SUBJECT_MANIFEST_SCHEMA_V2.to_string(),
        "id": "fixture.release.subjects",
        "revision": WireUint::new(1),
        "entries": [{
            "occurrence": occurrence.as_str(),
            "repository": subject.repository().as_str(),
            "source_commit": subject.source_commit().as_str(),
            "source_content_digest": source_content.to_string(),
            "target_configuration_digest": configuration.to_string(),
            "build_id": subject.build_id().ok_or("fixture build")?.as_str(),
            "artifact_digest": subject.artifact_digest().ok_or("fixture artifact")?.to_string(),
        }],
    }))?;
    let context = ExpectedSubjectContext::new([(
        occurrence,
        ExpectedSubjectAxis {
            repository: subject.repository().clone(),
            source_commit: subject.source_commit().clone(),
            source_content_digest: Some(source_content),
            configuration: ExpectedSubjectConfiguration::Target(configuration),
            build_id: subject.build_id().cloned(),
            artifact_digest: subject.artifact_digest(),
        },
    )])?;
    Ok((bytes, context))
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
    Ok(admit_evidence_bytes(
        &serde_json::to_vec(&dto)?,
        &lineage,
        &execution,
        &context,
    )?)
}
