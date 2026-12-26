use eqm_application::attestation::{attest_archive, attest_snapshot};
use eqm_application::evaluation::{
    CurrentAcceptanceReason, CurrentAcceptanceStatus, CurrentReleaseCriteria,
    CurrentReleaseVerification, FrozenVerificationReports, HistoricalReplayError,
    HistoricalReplayRequest, evaluate_current_decision_acceptance, evaluate_decision_snapshot,
    prepare_frozen_participant_inputs, prepare_frozen_release_participant_inputs,
    recheck_historical_decision_receipt, replay_historical_decision,
};
use eqm_application::query::{DecisionChangeFeed, PreparedDecisionQuery};
use eqm_application::storage::{
    StoreLocation, StoreRoots, initialize_store_roots, install_staged_evidence_object,
    open_read_only_store,
    sqlite::{
        DecisionArchiveError, FreezeEvaluationError, FreezeEvaluationRequest,
        FrozenEvaluationInputs, FrozenSupportingInput, FrozenVerificationInput, ImportDelivery,
        IndexPublicationError, ReadOnlyEvidenceIndex, StoreEvidenceIndex, SupportingRecordError,
        SupportingRecordExpectation,
    },
    stage_evidence_object,
};
use eqm_application::trust::decision_signing::{
    AttestationSigningAuthority, DecisionSigner, DecisionSigningError, sign_stored_decision,
};
use eqm_application::{
    AdmittedFacetRequest, AdmittedParticipantConformance, AdmittedParticipantError,
    CompleteEvidenceDelivery, EvidenceVerifier, PreparedObligationIdentities, PreparedObligations,
    VerificationError, VerificationReport, VerificationRequest,
    evaluate_admitted_participant_conformance_with_verification,
    evaluate_frozen_participant_conformance,
};
use eqm_domain::{
    DurationMillis, OccurrenceId, SelectorText, Sha256Digest, TargetConfigurationDigest,
    TrustConfigurationDigest,
};
use eqm_engine::{
    CampaignPolicy, CompleteCoverageExpectation, ConformanceError, FacetStatus,
    FinalizedWorkspaceGraph, ObligationKey, VerificationBinding, VerificationObject,
};
use eqm_protocol::{
    AdmittedEvidenceV2, CanonicalSet, CheckedEvidenceResultV2, CheckedSubjectManifestV2,
    DecisionChangeSignalV2, DecisionPageCursorV2, DecisionPageFilterV2, DecisionPageLimits,
    DecisionPageOrderV2, DecisionPageViewV2, EvidenceAdmissionContext, EvidencePayloadV2Dto,
    ExpectedSubjectAxis, ExpectedSubjectConfiguration, ExpectedSubjectContext,
    MAX_DECISION_CURSOR_BYTES, MAX_REPORT_JSON_BYTES, MIN_DECISION_PAGE_BYTES,
    SUBJECT_MANIFEST_SCHEMA_V2, SubjectMatchMode, WireUint,
};
use eqm_runner::CancellationToken;
use sigstore_verify::crypto::{KeyPair, VerificationKey};
use sigstore_verify::types::{DsseEnvelope, SignatureBytes};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::io::Write;
use std::num::NonZeroUsize;

pub(super) struct Fixture<'a> {
    pub(super) graph: &'a FinalizedWorkspaceGraph,
    pub(super) preparation: &'a PreparedObligations<'a>,
    pub(super) replacement: &'a PreparedObligations<'a>,
    pub(super) unpinned: Option<&'a PreparedObligations<'a>>,
    pub(super) identities: &'a PreparedObligationIdentities,
    pub(super) campaign: CampaignPolicy,
    pub(super) admitted: &'a AdmittedEvidenceV2,
    pub(super) context: &'a EvidenceAdmissionContext,
    pub(super) reencoded: &'a AdmittedEvidenceV2,
    pub(super) runtime: (Sha256Digest, &'a [u8]),
    pub(super) release: &'a eqm_domain::ReleaseRecord,
    pub(super) release_bytes: &'a [u8],
    pub(super) revoked_release: &'a VerificationReport,
    pub(super) reencoded_release: CurrentReleaseVerification<'a>,
    pub(super) other_release: Option<CurrentReleaseVerification<'a>>,
    pub(super) stronger: Option<(
        &'a PreparedObligations<'a>,
        &'a PreparedObligationIdentities,
    )>,
    pub(super) target_configuration: TargetConfigurationDigest,
    pub(super) request: &'a VerificationRequest<'a>,
    pub(super) alternate_request: &'a VerificationRequest<'a>,
    pub(super) report: &'a VerificationReport,
    pub(super) alternate_report: &'a VerificationReport,
    pub(super) supporting_reports: [(&'a VerificationRequest<'a>, &'a VerificationReport); 2],
    pub(super) extra_mandatory_inventory: (&'a VerificationRequest<'a>, &'a VerificationReport),
    pub(super) expected_status: FacetStatus,
    pub(super) extended_checks: bool,
    pub(super) verifier_calls: &'a std::cell::Cell<usize>,
    pub(super) historical_verifier: &'a dyn EvidenceVerifier,
    pub(super) configure_historical:
        &'a dyn Fn(&VerificationRequest<'_>, bool) -> Result<(), VerificationError>,
    pub(super) facet_expectations: &'a [CompleteCoverageExpectation],
    pub(super) facet_deliveries: &'a [CompleteEvidenceDelivery<'a>],
}

fn compare_evaluators<'a, 'v>(
    frozen: &FrozenEvaluationInputs,
    make_requests: impl Fn() -> BTreeMap<ObligationKey, Option<AdmittedFacetRequest<'a>>>,
    trust: TrustConfigurationDigest,
    reports: &'v [(&'v VerificationRequest<'v>, &'v VerificationReport)],
    mandatory: &BTreeMap<ObligationKey, BTreeSet<VerificationBinding>>,
) -> Result<AdmittedParticipantConformance<'a>, Box<dyn Error>> {
    let future_skew = Some(DurationMillis::new(1)?);
    let prepared = prepare_frozen_participant_inputs(
        frozen,
        make_requests(),
        trust,
        FrozenVerificationReports {
            reports,
            future_skew,
        },
    )?;
    let actual = evaluate_frozen_participant_conformance(prepared)?;
    let selected_reports: Vec<_> = reports.iter().map(|(_, report)| *report).collect();
    let available: BTreeMap<_, _> = make_requests()
        .into_iter()
        .filter_map(|(key, request)| request.map(|request| (key, request)))
        .collect();
    let applicable: BTreeMap<_, _> = mandatory
        .iter()
        .filter(|(key, _)| available.contains_key(*key))
        .map(|(key, bindings)| (key.clone(), bindings.clone()))
        .collect();
    let reference = evaluate_admitted_participant_conformance_with_verification(
        frozen.identities(),
        available,
        frozen.evaluated_at(),
        trust,
        eqm_application::evaluation::AdmittedVerificationInputs {
            reports: &selected_reports,
            additional_required: &applicable,
            future_skew,
        },
    )?;
    assert_eq!(actual.conformance(), reference.conformance());
    assert_eq!(actual.campaigns(), reference.campaigns());
    assert_eq!(
        actual.optional_verification(),
        reference.optional_verification()
    );
    assert_eq!(actual.frozen_generation(), Some(frozen.generation()));
    Ok(actual)
}

fn check_decision_changes(
    initial: &PreparedDecisionQuery,
    next: &PreparedDecisionQuery,
) -> Result<(), Box<dyn Error>> {
    use DecisionChangeSignalV2::{Changed, ResyncRequired, Unchanged};

    let mut feed = DecisionChangeFeed::new(initial)?;
    let ResyncRequired { current: start } = feed.poll(None) else {
        return Err("initial load requires an explicit resync".into());
    };
    assert_eq!(
        start.snapshot().to_string(),
        initial.scope().context.snapshot
    );
    feed.publish(initial)?;
    assert_eq!(feed.poll(Some(start)), Unchanged { current: start });

    feed.publish(next)?;
    let Changed {
        previous,
        current: observed,
    } = feed.poll(Some(start))
    else {
        return Err("immediate predecessor requires a transition".into());
    };
    assert_eq!(previous, start);
    assert_eq!(
        observed.snapshot().to_string(),
        next.scope().context.snapshot
    );
    let signal = eqm_protocol::to_bounded_json(&feed.poll(Some(start)), 512)?;
    let signal: serde_json::Value = serde_json::from_slice(&signal)?;
    assert_eq!(signal["outcome"], "changed");
    assert_eq!(signal["previous"]["sequence"], 0);
    assert_eq!(signal["current"]["sequence"], 1);
    assert_eq!(signal["current"]["snapshot"], next.scope().context.snapshot);

    // Simulate abandoned polls and a stalled reader. The producer retains
    // only one transition regardless of how often either reader polls.
    let held = feed.poll(Some(observed));
    for _ in 0..2_048 {
        let _ = feed.poll(Some(observed));
        feed.publish(initial)?;
        feed.publish(next)?;
    }
    feed.publish(initial)?;
    assert_eq!(held, Unchanged { current: observed });
    let ResyncRequired { current } = feed.poll(Some(observed)) else {
        return Err("slow consumer requires an explicit resync".into());
    };
    assert_eq!(current.snapshot(), start.snapshot());
    assert_ne!(current, start);
    assert!(matches!(feed.poll(Some(start)), ResyncRequired { .. }));
    assert_eq!(feed.poll(Some(current)), Unchanged { current });

    let other = DecisionChangeFeed::new(initial)?;
    assert!(matches!(other.poll(Some(current)), ResyncRequired { .. }));
    assert!(matches!(other.poll(Some(start)), ResyncRequired { .. }));
    Ok(())
}

fn check_decision_pages(
    views: &PreparedDecisionQuery,
    different_snapshot: &PreparedDecisionQuery,
) -> Result<(), Box<dyn Error>> {
    let whole = views.obligations();
    assert!(
        whole.result.len() >= 2,
        "pagination requires the broad fixture"
    );
    let filter = DecisionPageFilterV2 {
        view: DecisionPageViewV2::Obligations,
        unit: None,
        target: None,
        states: CanonicalSet::empty(),
    };
    let order = DecisionPageOrderV2::ObligationAscending;
    let one = DecisionPageLimits::new(1, MAX_REPORT_JSON_BYTES)?;
    let first_bytes = views.obligation_page(&filter, order, None, one)?;
    let first: serde_json::Value = serde_json::from_slice(&first_bytes)?;
    assert_eq!(first["outcome"], "page");
    assert_eq!(first["context"], serde_json::to_value(whole.context)?);
    assert_eq!(first["result"]["matching"], whole.result.len());
    assert_eq!(first["result"]["omitted_before"], 0);
    assert_eq!(first["result"]["omitted_after"], whole.result.len() - 1);
    assert_eq!(first["result"]["truncated"], true);
    assert_eq!(first["result"]["presentation_filtered"], false);

    let exact_limit = DecisionPageLimits::new(whole.result.len(), first_bytes.len())?;
    let limited = views.obligation_page(&filter, order, None, exact_limit)?;
    assert_eq!(limited, first_bytes);
    let below = DecisionPageLimits::new(whole.result.len(), first_bytes.len() - 1)?;
    let refused = views.obligation_page(&filter, order, None, below)?;
    assert!(refused.len() <= below.bytes());
    let refused: serde_json::Value = serde_json::from_slice(&refused)?;
    assert_eq!(refused["code"], "page_does_not_fit");
    assert!(refused.get("result").is_none());

    let cursor = serde_json::to_vec(&first["result"]["next_cursor"])?;
    let (parallel_limited, parallel_descending, foreign_cursor) = std::thread::scope(|scope| {
        let limited = scope.spawn(|| views.obligation_page(&filter, order, None, exact_limit));
        let descending = scope.spawn(|| {
            views.obligation_page(
                &filter,
                DecisionPageOrderV2::ObligationDescending,
                None,
                one,
            )
        });
        let foreign =
            scope.spawn(|| different_snapshot.obligation_page(&filter, order, Some(&cursor), one));
        (limited.join(), descending.join(), foreign.join())
    });
    assert_eq!(
        parallel_limited.map_err(|_| "limited page reader")??,
        first_bytes
    );
    let descending: serde_json::Value =
        serde_json::from_slice(&parallel_descending.map_err(|_| "descending page reader")??)?;
    assert_eq!(
        descending["result"]["records"][0],
        serde_json::to_value(whole.result.last().ok_or("last whole record")?)?
    );
    let refused: serde_json::Value =
        serde_json::from_slice(&foreign_cursor.map_err(|_| "foreign cursor page reader")??)?;
    assert_eq!(refused["code"], "cursor_context_mismatch");
    if whole.result.len() > 2 {
        let two = DecisionPageLimits::new(2, MAX_REPORT_JSON_BYTES)?;
        let expected = views.obligation_page(&filter, order, None, two)?;
        let exact = DecisionPageLimits::new(whole.result.len(), expected.len())?;
        assert_eq!(
            views.obligation_page(&filter, order, None, exact)?,
            expected
        );
    }
    let empty_filter = DecisionPageFilterV2 {
        unit: Some("fixture.not_in_the_saved_decision".into()),
        ..filter.clone()
    };
    let empty = views.obligation_page(&empty_filter, order, None, one)?;
    let empty: serde_json::Value = serde_json::from_slice(&empty)?;
    assert_eq!(empty["outcome"], "page");
    assert_eq!(empty["context"], first["context"]);
    assert_eq!(empty["result"]["matching"], 0);
    assert_eq!(empty["result"]["presentation_filtered"], true);
    assert_eq!(empty["result"]["records"], serde_json::json!([]));
    let snapshot = whole.context.snapshot.parse()?;
    let after = first["result"]["next_cursor"]["after"]
        .as_str()
        .ok_or("cursor anchor")?
        .parse()?;
    let outside = serde_json::to_vec(&DecisionPageCursorV2::new(
        snapshot,
        empty_filter.identity().ok_or("valid empty filter")?,
        order,
        after,
    ))?;
    let refusal = views.obligation_page(&empty_filter, order, Some(&outside), one)?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&refusal)?["code"],
        "cursor_position_unavailable"
    );
    let changed_filter = DecisionPageFilterV2 {
        states: CanonicalSet::from_members(vec![eqm_protocol::DecisionFacetStateV2::Unknown])?,
        ..filter.clone()
    };
    let findings_filter = DecisionPageFilterV2 {
        view: DecisionPageViewV2::Findings,
        ..filter.clone()
    };
    for (views, filter, order) in [
        (different_snapshot, &filter, order),
        (views, &changed_filter, order),
        (views, &findings_filter, order),
        (views, &filter, DecisionPageOrderV2::ObligationDescending),
    ] {
        let result = views.obligation_page(filter, order, Some(&cursor), one)?;
        let result: serde_json::Value = serde_json::from_slice(&result)?;
        assert_eq!(result["code"], "cursor_context_mismatch");
        assert!(result.get("result").is_none());
    }
    for (view, matching) in [
        (
            DecisionPageViewV2::Findings,
            views.findings().result.obligations.len(),
        ),
        (
            DecisionPageViewV2::InventoryAndExposure,
            views.inventory_and_exposure().result.len(),
        ),
        (DecisionPageViewV2::Waivers, views.waivers().result.len()),
    ] {
        let filter = DecisionPageFilterV2 {
            view,
            ..filter.clone()
        };
        let bytes = views.obligation_page(&filter, order, None, one)?;
        let page: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(page["context"], first["context"]);
        assert_eq!(page["result"]["matching"], matching);
        assert_eq!(
            page["result"]["presentation_filtered"],
            matching != whole.result.len()
        );
    }
    let small = DecisionPageLimits::new(1, MIN_DECISION_PAGE_BYTES)?;
    let malformed = vec![b' '; MAX_DECISION_CURSOR_BYTES + 1];
    let refused = views.obligation_page(&filter, order, Some(&malformed), small)?;
    assert!(refused.len() <= MIN_DECISION_PAGE_BYTES);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&refused)?["code"],
        "invalid_cursor"
    );

    for direction in [order, DecisionPageOrderV2::ObligationDescending] {
        let mut next = None;
        let mut observed = Vec::new();
        for expected_before in 0..whole.result.len() {
            let reply = views.obligation_page(&filter, direction, next.as_deref(), one)?;
            let page: serde_json::Value = serde_json::from_slice(&reply)?;
            assert_eq!(page["context"], first["context"]);
            let result = &page["result"];
            assert_eq!(result["omitted_before"], expected_before);
            assert_eq!(
                result["omitted_after"],
                whole.result.len() - expected_before - 1
            );
            observed.push(
                result["records"][0]["reference"]
                    .as_str()
                    .ok_or("paged obligation")?
                    .to_owned(),
            );
            next = result
                .get("next_cursor")
                .map(serde_json::to_vec)
                .transpose()?;
        }
        assert!(next.is_none());
        let mut expected: Vec<_> = whole
            .result
            .iter()
            .map(|record| record.reference.clone())
            .collect();
        if direction == DecisionPageOrderV2::ObligationDescending {
            expected.reverse();
        }
        assert_eq!(observed, expected);
    }
    Ok(())
}

fn install<'a>(
    store: &'a StoreRoots,
    bytes: &[u8],
) -> Result<eqm_application::storage::InstalledEvidenceObject<'a>, Box<dyn Error>> {
    let mut file = tempfile::tempfile()?;
    file.write_all(bytes)?;
    let limit = NonZeroUsize::new(bytes.len()).ok_or("empty fixture original")?;
    let staged = stage_evidence_object(store, &file, limit)?;
    Ok(install_staged_evidence_object(&staged)?)
}

fn assert_query_bytes(
    live: &PreparedDecisionQuery,
    archived: &PreparedDecisionQuery,
    obligation: Sha256Digest,
) -> Result<(), Box<dyn Error>> {
    fn encoded(
        query: &PreparedDecisionQuery,
        obligation: Sha256Digest,
    ) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(&(
            query.scope(),
            query.obligations(),
            query.explain(obligation),
            query.findings(),
            query.provenance(),
            query.inventory_and_exposure(),
            query.waivers(),
            query.summary(),
        ))
    }
    assert_eq!(encoded(live, obligation)?, encoded(archived, obligation)?);
    Ok(())
}

fn check_lifecycle_pages(
    original: &PreparedDecisionQuery,
    archived: &PreparedDecisionQuery,
    changed: &PreparedDecisionQuery,
) -> Result<(), Box<dyn Error>> {
    let filter = DecisionPageFilterV2 {
        view: DecisionPageViewV2::Obligations,
        unit: None,
        target: None,
        states: CanonicalSet::empty(),
    };
    let limits = DecisionPageLimits::new(1, MAX_REPORT_JSON_BYTES)?;
    let order = DecisionPageOrderV2::ObligationAscending;
    let bytes = original.obligation_page(&filter, order, None, limits)?;
    let first = eqm_protocol::parse_strict_limited(&bytes, limits.bytes())?;
    assert_eq!(first["outcome"], "page");
    assert_eq!(
        first["context"],
        serde_json::to_value(original.scope().context)?
    );
    assert_eq!(first["result"]["records"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        archived.obligation_page(&filter, order, None, limits)?,
        bytes
    );
    let cursor = serde_json::to_vec(
        first
            .get("result")
            .and_then(|result| result.get("next_cursor"))
            .ok_or("multi-record lifecycle cursor")?,
    )?;
    let live_next = original.obligation_page(&filter, order, Some(&cursor), limits)?;
    let archived_next = archived.obligation_page(&filter, order, Some(&cursor), limits)?;
    assert_eq!(live_next, archived_next);
    let continued = eqm_protocol::parse_strict_limited(&live_next, limits.bytes())?;
    let ordered = original.obligations();
    let second = ordered.result.get(1).ok_or("second saved obligation")?;
    assert_eq!(continued["outcome"], "page");
    assert_eq!(continued["context"], first["context"]);
    assert_eq!(
        continued["result"]["records"][0]["reference"],
        second.reference
    );
    assert_eq!(continued["result"]["omitted_before"], 1);
    let error = changed.obligation_page(&filter, order, Some(&cursor), limits)?;
    let error = eqm_protocol::parse_strict_limited(&error, limits.bytes())?;
    assert_eq!(error["outcome"], "error");
    assert_eq!(error["code"], "cursor_context_mismatch");
    assert_eq!(
        error["context"],
        serde_json::to_value(changed.scope().context)?
    );
    assert!(error.get("result").is_none());
    Ok(())
}

pub(super) fn capture_subject_bytes(
    subject: &eqm_domain::EvidenceSubject,
    target: &eqm_domain::TargetId,
    configuration: TargetConfigurationDigest,
) -> Result<Vec<u8>, Box<dyn Error>> {
    Ok(serde_json::to_vec(&serde_json::json!({
        "schema": SUBJECT_MANIFEST_SCHEMA_V2.to_string(),
        "id": "fixture.capture",
        "revision": WireUint::new(1),
        "entries": [{
            "occurrence": target.as_str(),
            "repository": subject.repository().as_str(),
            "source_commit": subject.source_commit().as_str(),
            "source_content_digest": Sha256Digest::hash_content(b"fixture source content").to_string(),
            "target_configuration_digest": configuration.to_string(),
            "build_id": subject.build_id().map(|value| value.as_str()).ok_or("fixture build")?,
            "artifact_digest": subject.artifact_digest().ok_or("fixture artifact")?.to_string(),
        }],
    }))?)
}

struct FixtureSigner {
    id: SelectorText,
    key: KeyPair,
    offline: bool,
    calls: Cell<usize>,
}

impl FixtureSigner {
    fn new(offline: bool) -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            id: SelectorText::new("fixture-local")?,
            key: KeyPair::generate_ecdsa_p256()?,
            offline,
            calls: Cell::new(0),
        })
    }

    fn sign_and_verify(
        &self,
        session: &eqm_application::PreparedSession,
        digest: Sha256Digest,
        expected: &eqm_protocol::InTotoStatementV2Dto,
    ) -> Result<DsseEnvelope, Box<dyn Error>> {
        let key = self.key.public_key_der()?;
        let authority = AttestationSigningAuthority::new(
            self.id.clone(),
            digest,
            VerificationKey::from_spki(&key)?,
            self,
        );
        assert!(authority.supports_offline());
        let before = self.calls.get();
        let wire = sign_stored_decision(
            session,
            digest,
            &self.id,
            true,
            &CancellationToken::default(),
            &authority,
        )?;
        let envelope: DsseEnvelope = serde_json::from_value(serde_json::to_value(wire)?)?;
        assert_eq!(
            envelope.payload.as_bytes(),
            eqm_protocol::canonical_member_bytes(expected)?
        );
        VerificationKey::from_spki(&key)?.verify(envelope.pae(), &envelope.signature.sig)?;
        assert_eq!(self.calls.get(), before + 1);
        Ok(envelope)
    }
}

impl DecisionSigner for FixtureSigner {
    fn identifier(&self) -> &SelectorText {
        &self.id
    }

    fn supports_offline(&self) -> bool {
        self.offline
    }

    fn sign(&self, bytes: &[u8]) -> Result<SignatureBytes, Box<dyn Error>> {
        self.calls.set(self.calls.get() + 1);
        Ok(self.key.sign(bytes)?)
    }
}

fn check_stored_signing(
    session: &eqm_application::PreparedSession,
    archived: eqm_application::storage::sqlite::DecisionArchiveReference,
    absent: Sha256Digest,
    expected: &eqm_protocol::InTotoStatementV2Dto,
    unknown: &eqm_protocol::InTotoStatementV2Dto,
) -> Result<(), Box<dyn Error>> {
    let signer = FixtureSigner::new(true)?;
    let key = signer.key.public_key_der()?;
    let digest = archived.decision();
    let pin = || VerificationKey::from_spki(&key);
    let authority = AttestationSigningAuthority::new(signer.id.clone(), digest, pin()?, &signer);
    let missing = AttestationSigningAuthority::new(signer.id.clone(), absent, pin()?, &signer);
    let cancellation = CancellationToken::default();
    let cancelled = CancellationToken::default();
    cancelled.cancel();
    assert!(authority.authorizes(&signer.id, digest));
    assert!(matches!(
        sign_stored_decision(session, digest, &signer.id, true, &cancelled, &authority),
        Err(DecisionSigningError::Cancelled)
    ));
    assert!(matches!(
        sign_stored_decision(session, absent, &signer.id, true, &cancelled, &missing),
        Err(DecisionSigningError::Cancelled)
    ));
    assert_eq!(signer.calls.get(), 0);
    let other_signer = SelectorText::new("fixture-other")?;
    let wrong_provider =
        AttestationSigningAuthority::new(other_signer.clone(), digest, pin()?, &signer);
    assert!(matches!(
        sign_stored_decision(
            session,
            digest,
            &other_signer,
            false,
            &cancellation,
            &authority
        ),
        Err(DecisionSigningError::SignerMismatch)
    ));
    assert!(matches!(
        sign_stored_decision(
            session,
            digest,
            &other_signer,
            false,
            &cancellation,
            &wrong_provider
        ),
        Err(DecisionSigningError::SignerMismatch)
    ));
    assert!(matches!(
        sign_stored_decision(
            session,
            absent,
            &signer.id,
            false,
            &cancellation,
            &authority
        ),
        Err(DecisionSigningError::DecisionMismatch)
    ));
    assert!(matches!(
        sign_stored_decision(session, absent, &signer.id, false, &cancellation, &missing),
        Err(DecisionSigningError::MissingArchive)
    ));
    assert_eq!(signer.calls.get(), 0);

    let no_offline = FixtureSigner::new(false)?;
    let online_authority = AttestationSigningAuthority::new(
        no_offline.id.clone(),
        digest,
        VerificationKey::from_spki(&no_offline.key.public_key_der()?)?,
        &no_offline,
    );
    assert!(!online_authority.supports_offline());
    assert!(matches!(
        sign_stored_decision(
            session,
            digest,
            &no_offline.id,
            true,
            &cancellation,
            &online_authority
        ),
        Err(DecisionSigningError::OfflineUnsupported)
    ));
    assert_eq!(no_offline.calls.get(), 0);

    let original = session
        .repository_root()
        .join(".eqm/store/objects")
        .join(archived.decision_original().to_string());
    let held = original.with_file_name("fixture-held-decision-original");
    std::fs::rename(&original, &held)?;
    let unavailable =
        sign_stored_decision(session, digest, &signer.id, true, &cancellation, &authority);
    std::fs::rename(&held, &original)?;
    assert!(matches!(
        unavailable,
        Err(DecisionSigningError::Attestation(_))
    ));
    assert_eq!(signer.calls.get(), 0);

    signer.sign_and_verify(session, digest, expected)?;
    signer.sign_and_verify(session, unknown.predicate.decision.parse()?, unknown)?;
    Ok(())
}

pub(super) fn check_capture(fixture: Fixture<'_>) -> Result<(), Box<dyn Error>> {
    let directory = super::example()?;
    let repository = directory.path().canonicalize()?;
    let store = initialize_store_roots(StoreLocation::Development {
        repository: &repository,
    })?;
    let subject = fixture.admitted.result().subject();
    assert_eq!(
        fixture.target_configuration.as_digest(),
        subject.target_configuration_digest()
    );
    let source = Sha256Digest::hash_content(b"fixture source content");
    let occurrence = OccurrenceId::new(fixture.admitted.result().target().as_str())?;
    let subject_bytes = capture_subject_bytes(
        subject,
        fixture.admitted.result().target(),
        fixture.target_configuration,
    )?;
    let manifest = CheckedSubjectManifestV2::from_bytes(&subject_bytes)?;
    let context = ExpectedSubjectContext::new([(
        occurrence,
        ExpectedSubjectAxis {
            repository: subject.repository().clone(),
            source_commit: subject.source_commit().clone(),
            source_content_digest: Some(source),
            configuration: ExpectedSubjectConfiguration::Target(fixture.target_configuration),
            build_id: subject.build_id().cloned(),
            artifact_digest: subject.artifact_digest(),
        },
    )])?;
    let subject_expectation = || SupportingRecordExpectation::SubjectManifest {
        digest: manifest.digest(),
        context: &context,
        mode: SubjectMatchMode::Completeness,
    };
    let installed_subjects = install(&store, &subject_bytes)?;
    let mut submitted_evidence = tempfile::tempfile()?;
    submitted_evidence.write_all(fixture.admitted.raw_bytes())?;
    let limit = NonZeroUsize::new(fixture.admitted.raw_bytes().len()).ok_or("import byte bound")?;
    let staged = stage_evidence_object(&store, &submitted_evidence, limit)?;
    let exact_original = staged.read_original()?;
    let readmitted = eqm_application::admit_evidence_bytes(
        exact_original.bytes(),
        fixture.admitted.lineage(),
        fixture.admitted.execution(),
        fixture.context,
    )?;
    assert_eq!(readmitted.raw_identity(), fixture.admitted.raw_identity());
    assert_eq!(
        readmitted.semantic_identity(),
        fixture.admitted.semantic_identity()
    );
    let wrong_context = EvidenceAdmissionContext {
        contract_digest: eqm_domain::ContractDigest::hash_content(b"another import context"),
        ..fixture.context.clone()
    };
    assert!(matches!(
        eqm_application::admit_evidence_bytes(
            exact_original.bytes(),
            fixture.admitted.lineage(),
            fixture.admitted.execution(),
            &wrong_context,
        ),
        Err(eqm_application::EvidenceConversionError::Admission(
            eqm_protocol::EvidenceAdmissionError::DigestMismatch
        ))
    ));
    let installed_evidence = install_staged_evidence_object(&staged)?;
    drop(staged);
    let installed_runtime = install(&store, fixture.runtime.1)?;
    let runtime_expectation = || SupportingRecordExpectation::RuntimeV1 {
        subject,
        digest: fixture.runtime.0,
    };
    let mut writer = StoreEvidenceIndex::open(&store)?;
    assert!(matches!(
        writer.commit_original(&installed_evidence, fixture.reencoded),
        Err(IndexPublicationError::ForeignOriginal)
    ));
    let committed = writer.commit_original(&installed_evidence, &readmitted)?;
    assert_eq!(committed.delivery(), ImportDelivery::NewAssertion);
    assert_eq!(committed.raw(), exact_original.digest());
    assert_eq!(committed.semantic(), readmitted.semantic_identity());
    assert!(writer.commit_supporting_original(&installed_subjects, &subject_expectation())?);
    let receipt = writer.commit_checked_verification(fixture.request, fixture.report)?;
    let runtime = [FrozenSupportingInput {
        raw: installed_runtime.digest(),
        expected: runtime_expectation(),
    }];
    let verification = [FrozenVerificationInput::for_checked_request(
        receipt,
        fixture.request,
    )?];
    let campaigns = [fixture.campaign.clone()];
    let coordinate = &fixture.campaign.coordinate;
    let obligation = fixture.identities.identities()[coordinate]
        .digest()
        .as_digest();
    let runtime_binding = VerificationBinding {
        object: VerificationObject::Runtime(fixture.runtime.0),
        ..fixture.request.binding().clone()
    };
    let mandatory = BTreeMap::from([(coordinate.clone(), BTreeSet::from([runtime_binding]))]);
    let comparisons = BTreeMap::new();
    let request = || -> Result<_, Box<dyn Error>> {
        Ok(FreezeEvaluationRequest {
            identities: fixture.identities,
            evaluator: fixture.preparation.evaluator_receipt(),
            campaigns: &campaigns,
            subjects: FrozenSupportingInput {
                raw: installed_subjects.digest(),
                expected: subject_expectation(),
            },
            supporting: &runtime,
            verification: &verification,
            required_verification: &mandatory,
            comparisons: &comparisons,
            evaluated_at: fixture.request.binding().evaluated_at,
            references: NonZeroUsize::new(32).ok_or("fixture reference budget")?,
            bytes: NonZeroUsize::new(128 * 1024).ok_or("fixture byte budget")?,
        })
    };
    assert!(matches!(
        writer.freeze_evaluation_inputs(request()?),
        Err(FreezeEvaluationError::Supporting(
            SupportingRecordError::MissingReference
        ))
    ));
    assert!(writer.commit_supporting_original(&installed_runtime, &runtime_expectation())?);
    let frozen = writer.freeze_evaluation_inputs(request()?)?;
    assert_eq!(frozen.evidence().len(), 1);
    assert_eq!(frozen.evidence()[0].lineage(), fixture.admitted.lineage());
    assert_eq!(
        frozen.evidence()[0].original().bytes(),
        fixture.admitted.raw_bytes()
    );
    assert_eq!(frozen.subjects().bytes(), subject_bytes);
    assert_eq!(frozen.supporting()[0].bytes(), fixture.runtime.1);
    assert_eq!(frozen.verification()[0].receipt().digest(), receipt);
    assert!(!frozen.verification()[0].material().is_empty());
    assert_eq!(frozen.identities(), fixture.identities);
    assert_eq!(
        frozen.evaluator().map(|value| value.digest()),
        fixture.identities.evaluator_receipt()
    );
    assert_eq!(frozen.campaigns(), &campaigns);
    assert_eq!(
        frozen.evaluated_at(),
        fixture.request.binding().evaluated_at
    );

    let saved = &frozen.evidence()[0];
    let captured_admission = eqm_application::admit_evidence_bytes(
        saved.original().bytes(),
        saved.lineage(),
        fixture.admitted.execution(),
        fixture.context,
    )?;
    let [expectation] = fixture.facet_deliveries else {
        return Err("one exact delivery from the original capture".into());
    };
    let mut captured_delivery = *expectation;
    captured_delivery.delivery.admitted = &captured_admission;
    let captured_deliveries = [captured_delivery];
    let trust = fixture.request.binding().trust_configuration;
    let facet = || AdmittedFacetRequest {
        expected: fixture.facet_expectations,
        deliveries: &captured_deliveries,
        campaign: Some(&fixture.campaign),
        references: None,
    };
    let facets = || {
        let mut inputs: BTreeMap<_, _> = fixture
            .identities
            .universe()
            .coordinates()
            .iter()
            .cloned()
            .map(|key| (key, None))
            .collect();
        inputs.insert(coordinate.clone(), Some(facet()));
        inputs
    };
    let reports = [(fixture.request, fixture.report)];
    let [release, runtime_report] = fixture.supporting_reports;
    let full_reports = [reports[0], release, runtime_report];
    let mut full_verification = vec![
        FrozenVerificationInput::for_checked_request(receipt, fixture.request)?,
        FrozenVerificationInput::for_checked_request(
            writer.commit_checked_verification(release.0, release.1)?,
            release.0,
        )?,
        FrozenVerificationInput::for_checked_request(
            writer.commit_checked_verification(runtime_report.0, runtime_report.1)?,
            runtime_report.0,
        )?,
    ];
    if fixture.extended_checks {
        let alternate_receipt = writer
            .commit_checked_verification(fixture.alternate_request, fixture.alternate_report)?;
        assert_ne!(alternate_receipt, receipt);
        full_verification.push(FrozenVerificationInput::for_checked_request(
            alternate_receipt,
            fixture.alternate_request,
        )?);
    }
    let mut full_request = request()?;
    full_request.verification = &full_verification;
    let full_capture = writer.freeze_evaluation_inputs(full_request)?;
    let before_calls = fixture.verifier_calls.get();
    let full_result = compare_evaluators(&full_capture, facets, trust, &full_reports, &mandatory)?;
    assert_eq!(fixture.verifier_calls.get(), before_calls);
    let decision = &full_result.conformance().resolution().decisions()[coordinate];
    assert_eq!(decision.status(), fixture.expected_status, "{decision:?}");
    assert_eq!(decision.verification().len(), full_reports.len());
    if !fixture.extended_checks {
        let snapshot = evaluate_decision_snapshot(
            fixture.graph,
            prepare_frozen_participant_inputs(
                &full_capture,
                facets(),
                trust,
                FrozenVerificationReports {
                    reports: &full_reports,
                    future_skew: Some(DurationMillis::new(1)?),
                },
            )?,
            None,
        )?;
        assert_eq!(snapshot.result().conformance(), full_result.conformance());
        let value: serde_json::Value = serde_json::from_slice(snapshot.bytes())?;
        let statement = attest_snapshot(&snapshot)?;
        if fixture.expected_status == FacetStatus::Waived {
            let applied_id = eqm_application::query::contributing_waiver(decision)
                .ok_or("checked explanation contributing waiver")?;
            assert_eq!(
                statement.predicate.waivers.as_slice(),
                &[applied_id.to_string()]
            );
            assert!(
                value["outcome"]["facets"]
                    .as_array()
                    .ok_or("snapshot facets")?
                    .iter()
                    .any(|facet| facet["waiver"]["applied"] == applied_id.as_str())
            );
            let views = PreparedDecisionQuery::from_snapshot(&snapshot)?;
            let waiver = views.waivers();
            assert_eq!(waiver.context.snapshot, snapshot.digest().to_string());
            let applied = waiver
                .result
                .iter()
                .find(|item| item.assessment["waiver"]["applied"].is_string());
            assert!(
                applied
                    .is_some_and(|item| item.state == eqm_protocol::DecisionFacetStateV2::Waived)
            );
            assert!(
                views
                    .findings()
                    .result
                    .obligations
                    .iter()
                    .any(|item| item.state == eqm_protocol::DecisionFacetStateV2::Waived)
            );
        } else if fixture.expected_status == FacetStatus::Failed {
            let archived = writer.archive_decision(snapshot.digest(), &snapshot)?;
            drop(writer);
            let session = super::session_for(&repository)?;
            let signer = FixtureSigner::new(true)?;
            let envelope = signer.sign_and_verify(&session, archived.decision(), &statement)?;
            let signed =
                eqm_protocol::InTotoStatementV2Dto::from_json(envelope.payload.as_bytes())?;
            assert!(signed.predicate.facet_outcomes.contains(
                &eqm_protocol::AttestationFacetOutcomeV2Dto {
                    obligation: obligation.to_string(),
                    status: eqm_protocol::DecisionFacetStateV2::Failed,
                },
            ));
            assert!(signed.predicate.waivers.is_empty());
            let body: serde_json::Value = serde_json::from_slice(envelope.payload.as_bytes())?;
            for field in [
                "release_approval",
                "release_authorization",
                "release_status",
            ] {
                assert!(body["predicate"].get(field).is_none());
            }
        }
        return Ok(());
    }
    let installed_release = install(&store, fixture.release_bytes)?;
    let release_subject = eqm_engine::ReleaseSubject::from(fixture.release);
    let release_expectation = || SupportingRecordExpectation::Release {
        subject: &release_subject,
        digest: fixture.release.record_digest(),
    };
    assert!(writer.commit_supporting_original(&installed_release, &release_expectation())?);
    let release_support = [
        FrozenSupportingInput {
            raw: installed_runtime.digest(),
            expected: runtime_expectation(),
        },
        FrozenSupportingInput {
            raw: installed_release.digest(),
            expected: release_expectation(),
        },
    ];
    let release_capture_request = || -> Result<_, Box<dyn Error>> {
        Ok(FreezeEvaluationRequest {
            supporting: &release_support,
            verification: &full_verification,
            ..request()?
        })
    };
    let candidate = eqm_domain::EvidenceSubject::new(
        subject.repository().clone(),
        Sha256Digest::hash_content(subject.repository().as_str().as_bytes()),
        subject.scope().clone(),
        subject.source_commit().clone(),
        subject.build_id().cloned(),
        subject.artifact_digest(),
        subject.target_configuration_digest(),
    );
    let release_capture = writer.freeze_evaluation_inputs(release_capture_request()?)?;
    assert!(matches!(
        prepare_frozen_release_participant_inputs(
            &release_capture,
            facets(),
            trust,
            FrozenVerificationReports {
                reports: &full_reports,
                future_skew: Some(DurationMillis::new(1)?),
            },
            &eqm_domain::EvidenceSubject::new(
                candidate.repository().clone(),
                candidate.repository_id_digest(),
                candidate.scope().clone(),
                candidate.source_commit().clone(),
                candidate.build_id().cloned(),
                Some(Sha256Digest::hash_content(
                    b"substituted replay candidate artifact"
                )),
                candidate.target_configuration_digest(),
            ),
        ),
        Err(AdmittedParticipantError::FrozenInput)
    ));
    let release_snapshot = evaluate_decision_snapshot(
        fixture.graph,
        prepare_frozen_release_participant_inputs(
            &release_capture,
            facets(),
            trust,
            FrozenVerificationReports {
                reports: &full_reports,
                future_skew: Some(DurationMillis::new(1)?),
            },
            &candidate,
        )?,
        None,
    )?;
    // Freeze both controls while the shared facet deliveries still describe
    // every original in this campaign. Later checks admit additional deliveries.
    let removed_binding_control = if fixture.stronger.is_some() {
        let (inventory_request, inventory_report) = fixture.extra_mandatory_inventory;
        let reports = [
            full_reports[0],
            release,
            runtime_report,
            (inventory_request, inventory_report),
        ];
        let verification = reports
            .iter()
            .map(|&(request, report)| {
                Ok::<_, Box<dyn Error>>(FrozenVerificationInput::for_checked_request(
                    writer.commit_checked_verification(request, report)?,
                    request,
                )?)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut expanded = mandatory.clone();
        expanded
            .get_mut(coordinate)
            .ok_or("fixture mandatory coordinate")?
            .insert(inventory_request.binding().clone());
        let mut evaluate = |label, required_verification| -> Result<_, Box<dyn Error>> {
            let capture = writer
                .freeze_evaluation_inputs(FreezeEvaluationRequest {
                    required_verification,
                    verification: &verification,
                    ..release_capture_request()?
                })
                .map_err(|error| format!("{label} freeze: {error}"))?;
            let prepared = prepare_frozen_release_participant_inputs(
                &capture,
                facets(),
                trust,
                FrozenVerificationReports {
                    reports: &reports,
                    future_skew: Some(DurationMillis::new(1)?),
                },
                &candidate,
            )
            .map_err(|error| format!("{label} prepare: {error}"))?;
            Ok(evaluate_decision_snapshot(fixture.graph, prepared, None)
                .map_err(|error| format!("{label} evaluation: {error}"))?)
        };
        Some((
            evaluate("mandatory inventory", &expanded)?,
            evaluate("optional inventory", &mandatory)?,
        ))
    } else {
        None
    };
    let release_record: serde_json::Value = serde_json::from_slice(release_snapshot.bytes())?;
    assert_eq!(
        release_record["inputs"]["release_candidate_subject"],
        Sha256Digest::hash_content(&eqm_protocol::canonical_evidence_subject_v2(&candidate)?)
            .to_string()
    );
    assert_eq!(
        release_snapshot
            .result()
            .conformance()
            .resolution()
            .decisions()[coordinate]
            .status(),
        FacetStatus::Satisfied
    );
    let alternate_encoding = |bytes: &[u8]| {
        let mut alternative = bytes.to_vec();
        alternative.push(b'\n');
        install(&store, &alternative)
    };
    let alternative_release = alternate_encoding(fixture.release_bytes)?;
    let alternative_runtime = alternate_encoding(fixture.runtime.1)?;
    assert_ne!(alternative_release.digest(), installed_release.digest());
    assert_ne!(alternative_runtime.digest(), installed_runtime.digest());
    writer.commit_supporting_original(&alternative_release, &release_expectation())?;
    writer.commit_supporting_original(&alternative_runtime, &runtime_expectation())?;
    let alternative_support = |object: &VerificationObject| {
        [
            FrozenSupportingInput {
                raw: if matches!(object, VerificationObject::Runtime(_)) {
                    alternative_runtime.digest()
                } else {
                    installed_runtime.digest()
                },
                expected: runtime_expectation(),
            },
            FrozenSupportingInput {
                raw: if matches!(object, VerificationObject::Release(_)) {
                    alternative_release.digest()
                } else {
                    installed_release.digest()
                },
                expected: release_expectation(),
            },
        ]
    };
    let mut substitution_archives = Vec::new();
    for object in [
        VerificationObject::Runtime(fixture.runtime.0),
        VerificationObject::Release(fixture.release.record_digest()),
    ] {
        let supporting = alternative_support(&object);
        let captured = writer.freeze_evaluation_inputs(FreezeEvaluationRequest {
            supporting: &supporting,
            ..release_capture_request()?
        })?;
        let decision = evaluate_decision_snapshot(
            fixture.graph,
            prepare_frozen_release_participant_inputs(
                &captured,
                facets(),
                trust,
                FrozenVerificationReports {
                    reports: &full_reports,
                    future_skew: Some(DurationMillis::new(1)?),
                },
                &candidate,
            )?,
            None,
        )?;
        let facet = &decision.result().conformance().resolution().decisions()[coordinate];
        assert_eq!(facet.status(), FacetStatus::Unknown);
        assert!(facet.verification().iter().any(|assessment| {
            assessment.binding().object == object
                && assessment
                    .reasons()
                    .contains(&eqm_engine::VerificationReason::MissingFacts)
        }));
        let archive = writer.archive_decision(decision.digest(), &decision)?;
        substitution_archives.push((object, archive, decision.bytes().to_vec()));
    }
    let snapshot_for = |skew, reports| -> Result<_, Box<dyn Error>> {
        Ok(evaluate_decision_snapshot(
            fixture.graph,
            prepare_frozen_participant_inputs(
                &full_capture,
                facets(),
                trust,
                FrozenVerificationReports {
                    reports,
                    future_skew: Some(skew),
                },
            )?,
            None,
        )?)
    };
    let original_snapshot = snapshot_for(DurationMillis::new(1)?, &full_reports)?;
    let repeated_snapshot = snapshot_for(DurationMillis::new(1)?, &full_reports)?;
    assert_eq!(original_snapshot.digest(), repeated_snapshot.digest());
    assert_eq!(original_snapshot.bytes(), repeated_snapshot.bytes());
    assert_eq!(
        original_snapshot.result().conformance(),
        full_result.conformance()
    );
    assert_eq!(
        Sha256Digest::hash_domain(
            eqm_domain::DigestDomain::Decision,
            original_snapshot.bytes()
        ),
        original_snapshot.digest()
    );
    let changed_skew = snapshot_for(DurationMillis::new(2)?, &full_reports)?;
    assert_ne!(changed_skew.digest(), original_snapshot.digest());
    let record: serde_json::Value = serde_json::from_slice(original_snapshot.bytes())?;
    assert!(record["inputs"].get("release_candidate_subject").is_none());
    assert_eq!(record["kind"], "eqm:v2:decision");
    let revoked_reports = [
        reports[0],
        (release.0, fixture.revoked_release),
        runtime_report,
    ];
    let revoked_verification = revoked_reports
        .iter()
        .map(|&(request, report)| {
            let raw = writer.commit_checked_verification(request, report)?;
            Ok::<_, Box<dyn Error>>(FrozenVerificationInput::for_checked_request(raw, request)?)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut revoked_request = request()?;
    revoked_request.verification = &revoked_verification;
    let revoked_capture = writer.freeze_evaluation_inputs(revoked_request)?;
    let revoked_snapshot = evaluate_decision_snapshot(
        fixture.graph,
        prepare_frozen_participant_inputs(
            &revoked_capture,
            facets(),
            trust,
            FrozenVerificationReports {
                reports: &revoked_reports,
                future_skew: Some(DurationMillis::new(1)?),
            },
        )?,
        None,
    )?;
    assert_eq!(
        record["authority"]["evaluator_receipt"],
        fixture
            .identities
            .evaluator_receipt()
            .ok_or("fixture evaluator")?
            .to_string()
    );
    assert_eq!(
        record["inputs"]["evidence"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        record["scope"]["denominator"]["required"],
        fixture.identities.universe().coordinates().len()
    );
    assert!(record["scope"].get("tool_version").is_none());
    assert!(record["scope"].get("filters").is_none());
    let alternate_reports = [
        (fixture.alternate_request, fixture.alternate_report),
        release,
        runtime_report,
    ];
    assert_eq!(
        fixture.report.assessment(),
        fixture.alternate_report.assessment()
    );
    let without_evidence = |reports| -> Result<_, Box<dyn Error>> {
        Ok(evaluate_decision_snapshot(
            fixture.graph,
            prepare_frozen_participant_inputs(
                &full_capture,
                fixture
                    .identities
                    .universe()
                    .coordinates()
                    .iter()
                    .cloned()
                    .map(|coordinate| (coordinate, None))
                    .collect(),
                trust,
                FrozenVerificationReports {
                    reports,
                    future_skew: Some(DurationMillis::new(1)?),
                },
            )?,
            None,
        )?)
    };
    let before_missing_calls = fixture.verifier_calls.get();
    let missing_snapshot = without_evidence(&full_reports)?;
    let alternate_snapshot = without_evidence(&alternate_reports)?;
    assert_ne!(missing_snapshot.digest(), alternate_snapshot.digest());
    let primary: serde_json::Value = serde_json::from_slice(missing_snapshot.bytes())?;
    let mut alternate: serde_json::Value = serde_json::from_slice(alternate_snapshot.bytes())?;
    assert_ne!(
        alternate["inputs"]["selected_receipts"],
        primary["inputs"]["selected_receipts"]
    );
    alternate["inputs"]["selected_receipts"] = primary["inputs"]["selected_receipts"].clone();
    assert_eq!(alternate, primary);
    let missing_query = PreparedDecisionQuery::from_snapshot(&missing_snapshot)?;
    let missing_explanation = missing_query.explain(obligation);
    assert_eq!(
        missing_explanation.context.denominator.required.get() as usize,
        fixture.identities.universe().coordinates().len()
    );
    let unavailable = missing_explanation
        .result
        .ok_or("missing required obligation")?;
    assert_eq!(
        unavailable.state,
        eqm_protocol::DecisionFacetStateV2::Unavailable
    );
    assert!(
        missing_query
            .findings()
            .result
            .obligations
            .iter()
            .any(|value| std::ptr::eq(*value, unavailable))
    );
    assert_eq!(fixture.verifier_calls.get(), before_missing_calls);
    let unavailable_matrix = eqm_engine::generate_evaluated_matrix(
        eqm_engine::MatrixKind::Conformance,
        missing_snapshot.result().conformance().resolution(),
        Some(&coordinate.unit),
        Some(fixture.admitted.result().target()),
    )?;
    let [cell] = unavailable_matrix.cells.as_slice() else {
        return Err("one unavailable snapshot matrix cell".into());
    };
    assert_eq!(cell.value.status, eqm_engine::MatrixStatus::Unknown);
    assert!(cell.value.obligations.contains(coordinate));
    assert!(cell.value.diagnostics.is_empty());
    let verification = |reports| FrozenVerificationReports {
        reports,
        future_skew: None,
    };
    let checked =
        prepare_frozen_participant_inputs(&frozen, facets(), trust, verification(&reports))?;
    assert_eq!(checked.generation(), frozen.generation());
    assert_eq!(checked.unavailable_verification_count(), 2);
    assert_eq!(
        checked.unavailable_coordinate_count(),
        fixture.identities.universe().coordinates().len() - 1
    );
    let unavailable =
        prepare_frozen_participant_inputs(&frozen, facets(), trust, verification(&[]))?;
    assert_eq!(unavailable.unavailable_verification_count(), 3);
    let mut unavailable_coordinate = facets();
    unavailable_coordinate.insert(coordinate.clone(), None);
    let unavailable_coordinate = prepare_frozen_participant_inputs(
        &frozen,
        unavailable_coordinate,
        trust,
        verification(&[]),
    )?;
    assert_eq!(
        unavailable_coordinate.unavailable_verification_bindings(),
        &mandatory
    );
    let missing = compare_evaluators(
        &frozen,
        || {
            let mut requests = facets();
            requests.insert(coordinate.clone(), None);
            requests
        },
        trust,
        &[],
        &mandatory,
    )?;
    assert_eq!(missing.unavailable_verification(), &mandatory);
    assert!(
        !missing
            .conformance()
            .resolution()
            .decisions()
            .contains_key(coordinate)
    );

    let mut expired = request()?;
    expired.evaluated_at = "2026-08-01T05:00:00Z".parse()?;
    expired.verification = &[];
    let no_requirements = BTreeMap::new();
    expired.required_verification = &no_requirements;
    let stale = writer.freeze_evaluation_inputs(expired)?;
    let stale_snapshot = evaluate_decision_snapshot(
        fixture.graph,
        prepare_frozen_participant_inputs(
            &stale,
            facets(),
            trust,
            FrozenVerificationReports {
                reports: &[],
                future_skew: Some(DurationMillis::new(1)?),
            },
        )?,
        None,
    )?;
    assert_ne!(stale_snapshot.digest(), original_snapshot.digest());
    let stale_record: serde_json::Value = serde_json::from_slice(stale_snapshot.bytes())?;
    assert_eq!(stale_record["evaluated_at"], "2026-08-01T05:00:00Z");
    let stale = compare_evaluators(&stale, facets, trust, &[], &no_requirements)?;
    assert!(
        stale.conformance().resolution().decisions()[coordinate]
            .reasons()
            .contains(&eqm_engine::FacetReason::Freshness(
                eqm_engine::FreshnessStatus::Stale
            ))
    );
    let wrong_trust = eqm_domain::TrustConfigurationDigest::hash_content(b"alternate trust pin");
    assert!(matches!(
        prepare_frozen_participant_inputs(&frozen, facets(), wrong_trust, verification(&[])),
        Err(AdmittedParticipantError::Conformance(
            ConformanceError::ForeignEvaluationContext
        ))
    ));
    let foreign_reports = [(fixture.alternate_request, fixture.report)];
    assert!(matches!(
        prepare_frozen_participant_inputs(&frozen, facets(), trust, verification(&foreign_reports)),
        Err(AdmittedParticipantError::FrozenInput)
    ));
    assert!(matches!(
        prepare_frozen_participant_inputs(&frozen, BTreeMap::new(), trust, verification(&[])),
        Err(AdmittedParticipantError::Conformance(
            ConformanceError::IncompletePolicyResolution
        ))
    ));
    let mut incomplete_profile = coordinate.clone();
    incomplete_profile.profiles.clear();
    assert!(matches!(
        prepare_frozen_participant_inputs(
            &frozen,
            BTreeMap::from([(incomplete_profile, Some(facet()))]),
            trust,
            verification(&[]),
        ),
        Err(AdmittedParticipantError::Conformance(
            ConformanceError::UnexpectedCoordinate
        ))
    ));
    let mut another_transport = captured_delivery;
    another_transport.delivery.admitted = fixture.reencoded;
    let other_deliveries = [another_transport];
    let mut substituted = facets();
    substituted.insert(
        coordinate.clone(),
        Some(AdmittedFacetRequest {
            deliveries: &other_deliveries,
            ..facet()
        }),
    );
    assert!(matches!(
        prepare_frozen_participant_inputs(&frozen, substituted, trust, verification(&reports),),
        Err(AdmittedParticipantError::FrozenInput)
    ));
    let mut wrong_time = request()?;
    wrong_time.evaluated_at = "2026-01-02T03:04:06Z".parse()?;
    assert!(matches!(
        writer.freeze_evaluation_inputs(wrong_time),
        Err(FreezeEvaluationError::ForeignContext)
    ));
    let mut without_evaluator = request()?;
    without_evaluator.evaluator = None;
    assert!(matches!(
        writer.freeze_evaluation_inputs(without_evaluator),
        Err(FreezeEvaluationError::ForeignContext)
    ));
    let mut mixed = request()?;
    mixed.evaluator = fixture.replacement.evaluator_receipt();
    assert!(matches!(
        writer.freeze_evaluation_inputs(mixed),
        Err(FreezeEvaluationError::ForeignContext)
    ));
    let mut unrelated_campaign = campaigns[0].clone();
    unrelated_campaign.plan = "plan.unrelated".parse()?;
    let unrelated_campaigns = [unrelated_campaign];
    let mut wrong_plan = request()?;
    wrong_plan.campaigns = &unrelated_campaigns;
    assert!(matches!(
        writer.freeze_evaluation_inputs(wrong_plan),
        Err(FreezeEvaluationError::ForeignContext)
    ));
    let mut ambiguous = campaigns[0].clone();
    ambiguous.eligible.insert("campaign.other".parse()?);
    let ambiguous = [ambiguous];
    let mut wrong_campaign = request()?;
    wrong_campaign.campaigns = &ambiguous;
    assert!(matches!(
        writer.freeze_evaluation_inputs(wrong_campaign),
        Err(FreezeEvaluationError::ForeignContext)
    ));
    let foreign_pin = TargetConfigurationDigest::hash_content(b"other target configuration");
    let mut foreign_subjects: serde_json::Value = serde_json::from_slice(&subject_bytes)?;
    foreign_subjects["entries"][0]["target_configuration_digest"] =
        serde_json::Value::String(foreign_pin.to_string());
    let foreign_subjects = serde_json::to_vec(&foreign_subjects)?;
    let foreign_manifest = CheckedSubjectManifestV2::from_bytes(&foreign_subjects)?;
    let foreign_context = ExpectedSubjectContext::new([(
        OccurrenceId::new(fixture.admitted.result().target().as_str())?,
        ExpectedSubjectAxis {
            repository: subject.repository().clone(),
            source_commit: subject.source_commit().clone(),
            source_content_digest: Some(source),
            configuration: ExpectedSubjectConfiguration::Target(foreign_pin),
            build_id: subject.build_id().cloned(),
            artifact_digest: subject.artifact_digest(),
        },
    )])?;
    let foreign_subjects = install(&store, &foreign_subjects)?;
    let foreign_expectation = || SupportingRecordExpectation::SubjectManifest {
        digest: foreign_manifest.digest(),
        context: &foreign_context,
        mode: SubjectMatchMode::Completeness,
    };
    assert!(writer.commit_supporting_original(&foreign_subjects, &foreign_expectation())?);
    let mut wrong_subjects = request()?;
    wrong_subjects.subjects = FrozenSupportingInput {
        raw: foreign_subjects.digest(),
        expected: foreign_expectation(),
    };
    assert!(matches!(
        writer.freeze_evaluation_inputs(wrong_subjects),
        Err(FreezeEvaluationError::ForeignContext)
    ));
    let mut wrong_runtime: serde_json::Value = serde_json::from_slice(fixture.runtime.1)?;
    wrong_runtime["target"] = serde_json::Value::String("ios".to_owned());
    wrong_runtime["subject"]["scope"]["target"] = serde_json::Value::String("ios".to_owned());
    wrong_runtime
        .as_object_mut()
        .ok_or("runtime fixture object")?
        .remove("facts_digest");
    let digest = Sha256Digest::hash_content(&eqm_protocol::canonical_member_bytes(&wrong_runtime)?);
    wrong_runtime["facts_digest"] = serde_json::Value::String(digest.to_string());
    let wrong_runtime = install(&store, &serde_json::to_vec(&wrong_runtime)?)?;
    let wrong_subject = eqm_domain::EvidenceSubject::new(
        subject.repository().clone(),
        subject.repository_id_digest(),
        eqm_domain::EvidenceScopeSubject::Target(eqm_domain::TargetId::new("ios")?),
        subject.source_commit().clone(),
        subject.build_id().cloned(),
        subject.artifact_digest(),
        subject.target_configuration_digest(),
    );
    let wrong_runtime_expectation = || SupportingRecordExpectation::RuntimeV1 {
        subject: &wrong_subject,
        digest,
    };
    assert!(writer.commit_supporting_original(&wrong_runtime, &wrong_runtime_expectation())?);
    let wrong_runtime = [FrozenSupportingInput {
        raw: wrong_runtime.digest(),
        expected: wrong_runtime_expectation(),
    }];
    let mut foreign_runtime = request()?;
    foreign_runtime.supporting = &wrong_runtime;
    assert!(matches!(
        writer.freeze_evaluation_inputs(foreign_runtime),
        Err(FreezeEvaluationError::ForeignContext)
    ));
    let mut wrong_expectations = fixture.facet_expectations.to_vec();
    wrong_expectations[0].structural.subject = wrong_subject;
    let wrong_facet = || AdmittedFacetRequest {
        expected: &wrong_expectations,
        ..facet()
    };
    let mut wrong_subject_requests = facets();
    wrong_subject_requests.insert(coordinate.clone(), Some(wrong_facet()));
    assert!(
        prepare_frozen_participant_inputs(
            &frozen,
            wrong_subject_requests,
            trust,
            verification(&reports),
        )
        .is_err()
    );
    assert!(
        evaluate_admitted_participant_conformance_with_verification(
            frozen.identities(),
            BTreeMap::from([(coordinate.clone(), wrong_facet())]),
            frozen.evaluated_at(),
            trust,
            eqm_application::evaluation::AdmittedVerificationInputs {
                reports: &[fixture.report],
                additional_required: &mandatory,
                future_skew: None,
            },
        )
        .is_err()
    );
    let mut no_space = request()?;
    no_space.bytes = NonZeroUsize::MIN;
    assert!(matches!(
        writer.freeze_evaluation_inputs(no_space),
        Err(FreezeEvaluationError::Supporting(
            SupportingRecordError::LimitExceeded
        ))
    ));

    // The native index deliberately owns one writer handle. A separate
    // SQLite connection supplies an uncommitted transaction for this fixture
    // so the read boundary is exercised while a change is pending.
    let pending = rusqlite::Connection::open(repository.join(".eqm/store/index/evidence.sqlite3"))?;
    pending
        .execute_batch("BEGIN IMMEDIATE; DELETE FROM main.supporting_originals WHERE kind = 1;")?;
    let during = writer.freeze_evaluation_inputs(request()?)?;
    assert_eq!(during.generation(), frozen.generation());
    assert_eq!(during.supporting(), frozen.supporting());
    pending.execute_batch("ROLLBACK;")?;
    drop(pending);

    let first_lineage = fixture.admitted.lineage();
    let retry_id = eqm_domain::AttemptId::new("attempt.frozen_retry")?;
    let retry_lineage =
        eqm_domain::EvidenceLineage::from_parts(eqm_domain::EvidenceLineageParts {
            plan: Some(first_lineage.plan().clone()),
            campaign: Some(first_lineage.campaign().clone()),
            run: Some(first_lineage.run().clone()),
            logical_case: Some(first_lineage.logical_case().clone()),
            attempt: Some(retry_id.clone()),
        })?;
    let retry_execution = eqm_domain::EvidenceExecution::new(
        retry_lineage.run().clone(),
        retry_lineage.logical_case().clone(),
        vec![retry_id],
    )?;
    let original = CheckedEvidenceResultV2::from_bytes(fixture.admitted.raw_bytes())?;
    let mut retry_record = original.record().clone();
    let EvidencePayloadV2Dto::Test { execution } = &mut retry_record.payload else {
        return Err("fixture executable evidence".into());
    };
    execution.attempts[0].outcome = "failed".to_owned();
    execution.counts.passed = WireUint::new(0);
    execution.counts.failed = WireUint::new(1);
    let retry_record = super::seal(retry_record)?;
    let retry = eqm_application::admit_evidence_bytes(
        retry_record.raw_bytes(),
        &retry_lineage,
        &retry_execution,
        fixture.context,
    )?;
    let installed_retry = install(&store, retry.raw_bytes())?;
    writer.commit_original(&installed_retry, &retry)?;
    let with_retry = writer.freeze_evaluation_inputs(request()?)?;
    let mut retry_delivery = captured_delivery;
    retry_delivery.delivery.admitted = &retry;
    let both_deliveries = [captured_delivery, retry_delivery];
    let unstable = compare_evaluators(
        &with_retry,
        || {
            let mut full = facets();
            full.insert(
                coordinate.clone(),
                Some(AdmittedFacetRequest {
                    deliveries: &both_deliveries,
                    ..facet()
                }),
            );
            full
        },
        trust,
        &reports,
        &mandatory,
    )?;
    let mut retry_requests = facets();
    retry_requests.insert(
        coordinate.clone(),
        Some(AdmittedFacetRequest {
            deliveries: &both_deliveries,
            ..facet()
        }),
    );
    let retry_snapshot = evaluate_decision_snapshot(
        fixture.graph,
        prepare_frozen_participant_inputs(
            &with_retry,
            retry_requests,
            trust,
            FrozenVerificationReports {
                reports: &reports,
                future_skew: Some(DurationMillis::new(1)?),
            },
        )?,
        None,
    )?;
    assert_ne!(retry_snapshot.digest(), original_snapshot.digest());
    let retry_record: serde_json::Value = serde_json::from_slice(retry_snapshot.bytes())?;
    assert_eq!(
        retry_record["inputs"]["evidence"].as_array().map(Vec::len),
        Some(2)
    );
    let history = retry_record["outcome"]["facets"]
        .as_array()
        .ok_or("snapshot facets")?
        .iter()
        .find_map(|facet| facet["campaign"].get("retry_history"))
        .ok_or("snapshot retry history")?;
    assert_eq!(history["state"], "unstable");
    let attempts = history["cases"][0]["attempts"]
        .as_array()
        .ok_or("retry attempts")?;
    assert_eq!(attempts.len(), 2);
    for (expected_attempt, expected_outcome) in [
        (first_lineage.attempt(), "passed"),
        (retry_lineage.attempt(), "failed"),
    ] {
        let attempt = attempts
            .iter()
            .find(|value| value["lineage"]["attempt"] == expected_attempt.as_str())
            .ok_or("retry attempt lineage")?;
        assert_eq!(
            attempt["assertions"][0]["outcomes"][0]["outcome"],
            expected_outcome
        );
    }
    let permuted_deliveries = [both_deliveries[1], both_deliveries[0]];
    let mut permuted = facets();
    permuted.insert(
        coordinate.clone(),
        Some(AdmittedFacetRequest {
            deliveries: &permuted_deliveries,
            ..facet()
        }),
    );
    let permuted = evaluate_decision_snapshot(
        fixture.graph,
        prepare_frozen_participant_inputs(
            &with_retry,
            permuted,
            trust,
            FrozenVerificationReports {
                reports: &reports,
                future_skew: Some(DurationMillis::new(1)?),
            },
        )?,
        None,
    )?;
    assert_eq!(permuted.digest(), retry_snapshot.digest());
    assert_eq!(permuted.bytes(), retry_snapshot.bytes());
    let required = with_retry.identities().universe().coordinates();
    let current_target = fixture.admitted.result().target();
    let indexes = eqm_engine::AffectedIndexes {
        all_units: required.iter().map(|key| key.unit.clone()).collect(),
        all_obligations: required.clone(),
        target_units: BTreeMap::from([(
            current_target.clone(),
            BTreeSet::from([coordinate.unit.clone()]),
        )]),
        unclassified_authority_paths: BTreeSet::from(["fixture/partial-authority.toml".into()]),
        ..eqm_engine::AffectedIndexes::default()
    };
    for (path, target) in [
        ("fixture/partial-authority.toml", None),
        ("fixture/target-only", Some(current_target.clone())),
        ("fixture/old-renamed-path", None),
        ("fixture/new-target", Some("newtarget".parse()?)),
    ] {
        let changes = BTreeSet::from([eqm_engine::ChangedFile {
            path: path.into(),
            target,
        }]);
        let affected = eqm_engine::analyze_affected_set(&indexes, &changes, &[]);
        assert!(affected.conservative, "{path}");
        assert_eq!(affected.obligations, *required, "{path}");
        let mut requests = facets();
        requests.insert(
            coordinate.clone(),
            Some(AdmittedFacetRequest {
                deliveries: &permuted_deliveries,
                ..facet()
            }),
        );
        requests.retain(|key, _| affected.obligations.contains(key));
        let candidate = evaluate_decision_snapshot(
            fixture.graph,
            prepare_frozen_participant_inputs(
                &with_retry,
                requests,
                trust,
                FrozenVerificationReports {
                    reports: &reports,
                    future_skew: Some(DurationMillis::new(1)?),
                },
            )?,
            None,
        )?;
        assert_eq!(candidate.digest(), retry_snapshot.digest(), "{path}");
        assert_eq!(candidate.bytes(), retry_snapshot.bytes(), "{path}");
    }
    let view_verifier_calls = fixture.verifier_calls.get();
    let views = PreparedDecisionQuery::from_snapshot(&retry_snapshot)?;
    let original_views = PreparedDecisionQuery::from_snapshot(&original_snapshot)?;
    for (snapshot, status, facet_status) in [
        (
            &original_snapshot,
            eqm_engine::MatrixStatus::Pass,
            eqm_protocol::DecisionFacetStateV2::Satisfied,
        ),
        (
            &retry_snapshot,
            eqm_engine::MatrixStatus::Unknown,
            eqm_protocol::DecisionFacetStateV2::Unknown,
        ),
    ] {
        let matrix = eqm_engine::generate_evaluated_matrix(
            eqm_engine::MatrixKind::Conformance,
            snapshot.result().conformance().resolution(),
            Some(&coordinate.unit),
            Some(fixture.admitted.result().target()),
        )?;
        let [cell] = matrix.cells.as_slice() else {
            return Err("one focused snapshot matrix cell".into());
        };
        assert_eq!(cell.value.status, status);
        assert!(cell.value.obligations.contains(coordinate));
        let statement = attest_snapshot(snapshot)?;
        let target = fixture.admitted.result().target();
        let expected = match snapshot.result().conformance().targets()[target].status() {
            eqm_engine::TargetConformance::Conformant => {
                eqm_protocol::AttestationTargetConformanceV2::Conformant
            }
            eqm_engine::TargetConformance::Nonconformant => {
                eqm_protocol::AttestationTargetConformanceV2::Nonconformant
            }
            eqm_engine::TargetConformance::ConditionallyConformant => {
                eqm_protocol::AttestationTargetConformanceV2::Conditional
            }
        };
        assert!(statement.predicate.target_outcomes.iter().any(|outcome| {
            outcome.target == target.as_str() && outcome.conformance == expected
        }));
        assert!(statement.predicate.facet_outcomes.contains(
            &eqm_protocol::AttestationFacetOutcomeV2Dto {
                obligation: obligation.to_string(),
                status: facet_status,
            },
        ));
        assert!(statement.predicate.waivers.is_empty());
    }
    check_decision_changes(&original_views, &views)?;
    if fixture.stronger.is_none() {
        check_decision_pages(&views, &original_views)?;
    }
    let scope = views.scope();
    let obligations = views.obligations();
    let findings = views.findings();
    let provenance = views.provenance();
    let summary = views.summary();
    let inventory = views.inventory_and_exposure();
    let waivers = views.waivers();
    for context in [
        obligations.context,
        findings.context,
        provenance.context,
        summary.context,
        inventory.context,
        waivers.context,
    ] {
        assert!(std::ptr::eq(context, scope.context));
    }
    assert_eq!(scope.context.snapshot, retry_snapshot.digest().to_string());
    assert_eq!(
        scope.context.denominator.required.get() as usize,
        obligations.result.len()
    );
    let explained = views.explain(obligation);
    assert!(std::ptr::eq(explained.context, scope.context));
    let explained = explained.result.ok_or("exact retry explanation")?;
    assert_eq!(explained.state, eqm_protocol::DecisionFacetStateV2::Unknown);
    assert!(
        findings
            .result
            .obligations
            .iter()
            .any(|finding| std::ptr::eq(*finding, explained))
    );
    assert!(
        provenance
            .result
            .obligations
            .iter()
            .any(|item| std::ptr::eq(*item, explained))
    );
    let case_history = &explained.assessment["campaign"]["retry_history"]["cases"][0];
    assert_eq!(case_history["attempts"].as_array().map(Vec::len), Some(2));
    assert!(
        explained.assessment["campaign"]["deliveries"]
            .as_array()
            .is_some_and(|deliveries| deliveries
                .iter()
                .any(|item| item["provenance"].is_string() && item["raw"].is_string()))
    );
    assert!(
        explained.assessment["reasons"]
            .as_array()
            .is_some_and(|reasons| {
                reasons
                    .iter()
                    .any(|reason| reason["kind"] == "outcome" && reason["state"] == "unstable")
            })
    );
    assert_eq!(
        summary
            .result
            .counts
            .values()
            .map(|count| count.get())
            .sum::<u64>(),
        scope.context.denominator.required.get()
    );
    assert_eq!(fixture.verifier_calls.get(), view_verifier_calls);
    assert!(
        unstable.conformance().resolution().decisions()[coordinate]
            .reasons()
            .contains(&eqm_engine::FacetReason::Outcome(
                eqm_engine::EvidenceOutcome::Unstable
            ))
    );
    assert!(matches!(
        prepare_frozen_participant_inputs(&with_retry, facets(), trust, verification(&reports)),
        Err(AdmittedParticipantError::FrozenInput)
    ));
    retry_delivery.coordinate = None;
    let unmapped_deliveries = [captured_delivery, retry_delivery];
    let mut unmapped = facets();
    unmapped.insert(
        coordinate.clone(),
        Some(AdmittedFacetRequest {
            deliveries: &unmapped_deliveries,
            ..facet()
        }),
    );
    assert!(matches!(
        prepare_frozen_participant_inputs(&with_retry, unmapped, trust, verification(&reports)),
        Err(AdmittedParticipantError::FrozenInput)
    ));

    // A later committed delivery changes the next generation. The
    // already captured originals remain available to the evaluator.
    let encoded_again = install(&store, fixture.reencoded.raw_bytes())?;
    writer.commit_original(&encoded_again, fixture.reencoded)?;
    let later = writer.freeze_evaluation_inputs(request()?)?;
    assert_ne!(later.generation(), frozen.generation());
    assert_eq!(later.evidence().len(), 3);
    assert_eq!(frozen.evidence().len(), 1);
    assert_eq!(
        frozen.verification()[0].receipt(),
        later.verification()[0].receipt()
    );
    let stronger = fixture
        .stronger
        .map(|(prepared, identities)| {
            let no_required = BTreeMap::new();
            let mut stronger = request()?;
            stronger.identities = identities;
            stronger.evaluator = prepared.evaluator_receipt();
            stronger.campaigns = &[];
            stronger.required_verification = &no_required;
            stronger.verification = &[];
            let captured = writer.freeze_evaluation_inputs(stronger)?;
            let unavailable = identities
                .universe()
                .coordinates()
                .iter()
                .cloned()
                .map(|coordinate| (coordinate, None))
                .collect();
            let snapshot = evaluate_decision_snapshot(
                fixture.graph,
                prepare_frozen_participant_inputs(
                    &captured,
                    unavailable,
                    trust,
                    FrozenVerificationReports {
                        reports: &[],
                        future_skew: Some(DurationMillis::new(1)?),
                    },
                )?,
                None,
            )?;
            Ok::<_, Box<dyn Error>>((
                snapshot,
                prepared
                    .evaluator_receipt()
                    .ok_or("stronger policy authority")?,
            ))
        })
        .transpose()?;
    assert!(matches!(
        writer.archive_decision(retry_snapshot.digest(), &original_snapshot),
        Err(DecisionArchiveError::Approval)
    ));
    let archived = writer.archive_decision(original_snapshot.digest(), &original_snapshot)?;
    assert_eq!(archived.decision(), original_snapshot.digest());
    assert_eq!(
        archived.decision_original(),
        eqm_domain::RawObjectDigest::hash_content(original_snapshot.bytes()).as_digest()
    );
    assert_eq!(
        writer.archive_decision(original_snapshot.digest(), &original_snapshot)?,
        archived
    );
    assert!(writer.is_archive_protected(frozen.subjects().digest().as_digest())?);
    assert!(writer.is_archive_protected(receipt.as_digest())?);
    let release_archive = writer.archive_decision(release_snapshot.digest(), &release_snapshot)?;
    let removed_binding_control = removed_binding_control
        .map(|(historical, current)| {
            let archived = writer.archive_decision(historical.digest(), &historical)?;
            Ok::<_, DecisionArchiveError>((archived, historical, current))
        })
        .transpose()?;
    drop(writer);
    let read_only = open_read_only_store(StoreLocation::Development {
        repository: &repository,
    })?
    .ok_or("existing evidence store")?;
    let mut reader = ReadOnlyEvidenceIndex::open(&read_only)?.ok_or("existing evidence index")?;
    let inspected = reader.freeze_evaluation_inputs(request()?)?;
    assert_eq!(inspected.generation(), later.generation());
    assert_eq!(inspected.evidence().len(), 3);
    assert_eq!(
        inspected.verification()[0].receipt(),
        later.verification()[0].receipt()
    );
    let budget = NonZeroUsize::new(2 * eqm_domain::MAX_RAW_EVIDENCE_BYTES).ok_or("read budget")?;
    assert!(
        reader
            .read_decision_archive(retry_snapshot.digest(), budget)?
            .is_none()
    );
    assert!(matches!(
        reader.read_decision_archive(original_snapshot.digest(), NonZeroUsize::MIN),
        Err(DecisionArchiveError::Limit)
    ));
    let opened = reader
        .read_decision_archive(original_snapshot.digest(), budget)?
        .ok_or("archived decision")?;
    assert_eq!(opened.reference(), archived);
    assert_eq!(opened.decision().bytes(), original_snapshot.bytes());
    assert_eq!(
        opened.inputs().digest().as_digest(),
        archived.input_original()
    );
    let archived_inputs: serde_json::Value = serde_json::from_slice(opened.inputs().bytes())?;
    assert!(archived_inputs.get("outcome").is_none());
    assert_eq!(archived_inputs["scope"], record["scope"]);
    assert_eq!(archived_inputs["inputs"], record["inputs"]);
    let live_statement = attest_snapshot(&original_snapshot)?;
    assert_eq!(attest_archive(&opened)?, live_statement);
    let unknown_reference = substitution_archives
        .first()
        .ok_or("saved substitution outcome")?
        .1;
    let unknown_archive = reader
        .read_decision_archive(unknown_reference.decision(), budget)?
        .ok_or("archived unknown decision")?;
    let unknown_statement = attest_archive(&unknown_archive)?;
    assert!(
        unknown_statement
            .predicate
            .facet_outcomes
            .iter()
            .any(|outcome| {
                outcome.obligation == obligation.to_string()
                    && outcome.status == eqm_protocol::DecisionFacetStateV2::Unknown
            })
    );
    check_stored_signing(
        &super::session_for(&repository)?,
        archived,
        retry_snapshot.digest(),
        &live_statement,
        &unknown_statement,
    )?;
    let saved_targets = record["outcome"]["targets"]
        .as_array()
        .ok_or("saved target outcomes")?;
    assert_eq!(
        live_statement.predicate.target_outcomes.len(),
        saved_targets.len()
    );
    for target in &live_statement.predicate.target_outcomes {
        let saved = saved_targets
            .iter()
            .find(|saved| saved["target"].as_str() == Some(target.target.as_str()))
            .ok_or("saved outcome for attested target")?;
        let unresolved: Vec<eqm_protocol::AttestationUnresolvedV2Dto> =
            serde_json::from_value(saved["unresolved"].clone())?;
        assert_eq!(target.unresolved, CanonicalSet::from_members(unresolved)?);
    }
    assert_eq!(
        live_statement.predicate.decision,
        archived.decision().to_string()
    );
    assert_eq!(
        live_statement.predicate.input_manifest,
        archived.input_original().to_string()
    );
    assert_eq!(
        live_statement.predicate.subject_manifest,
        installed_subjects.digest().to_string()
    );
    assert_eq!(live_statement.subject.len(), 1);
    assert_eq!(
        live_statement.subject[0].name,
        format!("occurrence:{}", fixture.admitted.result().target())
    );
    let raw_evidence: BTreeSet<_> = record["inputs"]["evidence"]
        .as_array()
        .ok_or("captured evidence")?
        .iter()
        .map(|entry| entry["raw"].as_str().ok_or("captured raw reference"))
        .collect::<Result<_, _>>()?;
    assert_eq!(
        live_statement
            .predicate
            .evidence
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        raw_evidence
    );
    let archived_views = PreparedDecisionQuery::from_archive(&opened)?;
    let original_views = PreparedDecisionQuery::from_snapshot(&original_snapshot)?;
    let stale_views = PreparedDecisionQuery::from_snapshot(&stale_snapshot)?;
    let before = original_views.explain(obligation);
    assert_eq!(
        before.result.ok_or("original saved explanation")?.state,
        eqm_protocol::DecisionFacetStateV2::Satisfied
    );
    let later = stale_views.explain(obligation);
    assert_eq!(before.context.denominator, later.context.denominator);
    assert_ne!(before.context.snapshot, later.context.snapshot);
    let finding = later.result.ok_or("stale saved explanation")?;
    assert!(finding.state.is_finding());
    assert!(
        finding.assessment["reasons"]
            .as_array()
            .ok_or("saved stale reasons")?
            .iter()
            .any(|reason| reason["kind"] == "freshness" && reason["state"] == "stale")
    );
    assert!(
        stale_views
            .findings()
            .result
            .obligations
            .iter()
            .any(|value| std::ptr::eq(*value, finding))
    );
    let invocation = serde_json::to_value(archived_views.provenance().result.invocation)?;
    for field in [
        "evaluator",
        "authority",
        "trust_configuration",
        "future_skew_ms",
    ] {
        assert_eq!(invocation[field], record[field]);
    }
    assert_query_bytes(&original_views, &archived_views, obligation)?;
    if fixture.stronger.is_none() {
        check_lifecycle_pages(&original_views, &archived_views, &views)?;
    }
    let archived_request = || -> Result<_, Box<dyn Error>> {
        let mut archived_request = request()?;
        archived_request.verification = &full_verification;
        Ok(archived_request)
    };
    let historical = reader.freeze_archived_decision_inputs(&opened, archived_request()?)?;
    assert_eq!(historical.evidence().len(), 1);
    assert_eq!(
        historical.evidence()[0].original(),
        frozen.evidence()[0].original()
    );
    let saved = &historical.evidence()[0];
    let historical_admission = eqm_application::admit_evidence_bytes(
        saved.original().bytes(),
        saved.lineage(),
        fixture.admitted.execution(),
        fixture.context,
    )?;
    let mut historical_delivery = captured_delivery;
    historical_delivery.delivery.admitted = &historical_admission;
    let historical_deliveries = [historical_delivery];
    let mut present_request = archived_request()?;
    present_request.evaluated_at = "2026-08-01T05:00:00Z".parse()?;
    assert_ne!(present_request.evaluated_at, opened.evaluated_at()?);
    assert!(matches!(
        reader.freeze_archived_decision_inputs(&opened, present_request),
        Err(FreezeEvaluationError::ForeignContext)
    ));
    let present_trust = fixture
        .replacement
        .evaluator_receipt()
        .ok_or("present evaluator")?
        .trust_configuration();
    assert_ne!(present_trust.as_digest(), opened.trust_configuration()?);
    let archived_at = opened.evaluated_at()?;
    let current_at = "2026-08-01T05:00:00Z".parse()?;
    assert!(matches!(
        eqm_application::verify_protected_input(
            fixture.request,
            fixture.historical_verifier,
            current_at
        ),
        Err(VerificationError::EvaluationTimeMismatch)
    ));
    let recheck = |request, disagreement| {
        (fixture.configure_historical)(request, disagreement)
            .map_err(HistoricalReplayError::Verification)?;
        recheck_historical_decision_receipt(
            &opened,
            &historical,
            request,
            fixture.historical_verifier,
        )
    };
    let calls = fixture.verifier_calls.get();
    let receipts = [
        recheck(fixture.request, false)?,
        recheck(release.0, false)?,
        recheck(runtime_report.0, false)?,
    ];
    assert_eq!(fixture.verifier_calls.get(), calls + receipts.len());
    let prepared_history = || {
        let mut historical_facets = facets();
        historical_facets.insert(
            coordinate.clone(),
            Some(AdmittedFacetRequest {
                deliveries: &historical_deliveries,
                ..facet()
            }),
        );
        HistoricalReplayRequest {
            frozen: &historical,
            facets: historical_facets,
            trust_configuration: trust,
            receipts: &receipts,
        }
    };
    let evaluator = fixture
        .preparation
        .evaluator_receipt()
        .ok_or("historic evaluator")?
        .identity();
    let mut incompatible = prepared_history();
    incompatible.trust_configuration = present_trust;
    assert!(matches!(
        replay_historical_decision(&opened, fixture.graph, incompatible, evaluator),
        Err(HistoricalReplayError::ForeignInputs)
    ));
    let replay = replay_historical_decision(&opened, fixture.graph, prepared_history(), evaluator)?;
    assert_eq!(replay.evaluated_at(), archived_at);
    assert_eq!(replay.decision(), original_snapshot.digest());
    assert_eq!(replay.bytes(), original_snapshot.bytes());

    let opened_release = reader
        .read_decision_archive(release_archive.decision(), budget)?
        .ok_or("archived release decision")?;
    let historical_release =
        reader.freeze_archived_decision_inputs(&opened_release, release_capture_request()?)?;
    let release_receipts = full_reports
        .iter()
        .map(|(request, _)| {
            (fixture.configure_historical)(request, false)
                .map_err(HistoricalReplayError::Verification)?;
            recheck_historical_decision_receipt(
                &opened_release,
                &historical_release,
                request,
                fixture.historical_verifier,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let release_replay = replay_historical_decision(
        &opened_release,
        fixture.graph,
        HistoricalReplayRequest {
            frozen: &historical_release,
            receipts: &release_receipts,
            ..prepared_history()
        },
        evaluator,
    )?;
    assert_eq!(release_replay.decision(), release_snapshot.digest());
    assert_eq!(release_replay.bytes(), release_snapshot.bytes());
    for (object, reference, bytes) in substitution_archives {
        let archive = reader
            .read_decision_archive(reference.decision(), budget)?
            .ok_or("archived supporting substitution")?;
        let supporting = alternative_support(&object);
        let captured = reader.freeze_archived_decision_inputs(
            &archive,
            FreezeEvaluationRequest {
                supporting: &supporting,
                ..release_capture_request()?
            },
        )?;
        let checked = full_reports
            .iter()
            .map(|(request, _)| {
                (fixture.configure_historical)(request, false)
                    .map_err(HistoricalReplayError::Verification)?;
                recheck_historical_decision_receipt(
                    &archive,
                    &captured,
                    request,
                    fixture.historical_verifier,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let replay = replay_historical_decision(
            &archive,
            fixture.graph,
            HistoricalReplayRequest {
                frozen: &captured,
                receipts: &checked,
                ..prepared_history()
            },
            evaluator,
        )?;
        assert_eq!(replay.bytes(), bytes.as_slice());
    }
    let original_authority = fixture
        .preparation
        .evaluator_receipt()
        .ok_or("historic authority")?;
    let criteria = CurrentReleaseCriteria {
        evaluated_at: archived_at,
        authority: original_authority,
        release: fixture.release,
        release_verification: Some(CurrentReleaseVerification {
            request: release.0,
            verification: release.1,
        }),
        runtime: Some(CurrentReleaseVerification {
            request: runtime_report.0,
            verification: runtime_report.1,
        }),
    };
    let baseline =
        evaluate_current_decision_acceptance(&opened_release, &release_snapshot, &criteria)?;
    if let Some((reference, historical, current)) = removed_binding_control {
        let inventory = fixture.extra_mandatory_inventory.1.assessment();
        assert!(
            historical.result().conformance().resolution().decisions()[coordinate]
                .verification()
                .contains(inventory)
        );
        assert!(current.result().optional_verification().contains(inventory));
        let archived = reader
            .read_decision_archive(reference.decision(), budget)?
            .ok_or("archive with additional verified inventory binding")?;
        let accepted = evaluate_current_decision_acceptance(&archived, &historical, &criteria)?;
        assert_eq!(
            accepted.status(),
            CurrentAcceptanceStatus::Acceptable,
            "{:?}",
            accepted.reasons()
        );
        let dropped = evaluate_current_decision_acceptance(&archived, &current, &criteria)?;
        assert_eq!(dropped.status(), CurrentAcceptanceStatus::Unacceptable);
        assert_eq!(
            dropped.reasons(),
            &BTreeSet::from([CurrentAcceptanceReason::InputsChanged])
        );
    }
    assert!(
        !baseline
            .reasons()
            .contains(&CurrentAcceptanceReason::DeploymentVerificationUnavailable),
        "{:?}",
        baseline.reasons(),
    );
    assert_eq!(baseline.decision(), release_replay.decision());
    let reencoded = fixture.reencoded_release;
    assert_eq!(reencoded.verification.assessment(), release.1.assessment());
    assert_eq!(
        reencoded.verification.effective_trust(),
        release.1.effective_trust()
    );
    assert_ne!(
        reencoded.verification.payload_digest(),
        release.1.payload_digest()
    );
    assert_eq!(
        eqm_domain::RawObjectDigest::hash_content(reencoded.request.originals().payload),
        alternative_release.digest()
    );
    for proof in [None, Some(reencoded)] {
        let unavailable = evaluate_current_decision_acceptance(
            &opened_release,
            &release_snapshot,
            &CurrentReleaseCriteria {
                release_verification: proof,
                ..criteria
            },
        )?;
        assert_ne!(unavailable.status(), CurrentAcceptanceStatus::Acceptable);
        assert!(
            unavailable
                .reasons()
                .contains(&CurrentAcceptanceReason::DeploymentVerificationUnavailable)
        );
    }
    for runtime in [
        None,
        Some(CurrentReleaseVerification {
            request: runtime_report.0,
            verification: fixture.alternate_report,
        }),
    ] {
        let unavailable = evaluate_current_decision_acceptance(
            &opened_release,
            &release_snapshot,
            &CurrentReleaseCriteria {
                runtime,
                ..criteria
            },
        )?;
        assert_ne!(unavailable.status(), CurrentAcceptanceStatus::Acceptable);
        assert!(
            unavailable
                .reasons()
                .contains(&CurrentAcceptanceReason::DeploymentVerificationUnavailable)
        );
    }
    if let Some(unpinned) = fixture.unpinned {
        let unavailable = evaluate_current_decision_acceptance(
            &opened_release,
            &release_snapshot,
            &CurrentReleaseCriteria {
                authority: unpinned.evaluator_receipt().ok_or("unpinned evaluator")?,
                ..criteria
            },
        )?;
        assert_eq!(unavailable.status(), CurrentAcceptanceStatus::Unknown);
        assert!(
            unavailable
                .reasons()
                .contains(&CurrentAcceptanceReason::CurrentAuthorityMismatch)
        );
    }
    if let Some((stronger_decision, stronger_authority)) = &stronger {
        assert_eq!(
            baseline.status(),
            CurrentAcceptanceStatus::Acceptable,
            "{:?}",
            baseline.reasons()
        );
        let updated = CurrentReleaseCriteria {
            authority: stronger_authority,
            release_verification: None,
            runtime: None,
            ..criteria
        };
        let updated = evaluate_current_decision_acceptance(&opened, stronger_decision, &updated)?;
        assert_eq!(updated.status(), CurrentAcceptanceStatus::Unacceptable);
        assert!(
            updated
                .reasons()
                .contains(&CurrentAcceptanceReason::PolicyChanged)
        );
    } else {
        let other = fixture
            .other_release
            .ok_or("release proof from another obligation")?;
        assert_eq!(
            other.verification.assessment().binding().object,
            release.1.assessment().binding().object
        );
        assert_ne!(
            other.verification.assessment().binding().obligation,
            release.1.assessment().binding().obligation
        );
        let substituted = CurrentReleaseCriteria {
            release_verification: Some(other),
            ..criteria
        };
        let substituted =
            evaluate_current_decision_acceptance(&opened_release, &release_snapshot, &substituted)?;
        assert!(
            substituted
                .reasons()
                .contains(&CurrentAcceptanceReason::DeploymentVerificationUnavailable)
        );
    }
    let expired = CurrentReleaseCriteria {
        evaluated_at: current_at,
        release_verification: None,
        runtime: None,
        ..criteria
    };
    let expired = evaluate_current_decision_acceptance(&opened, &stale_snapshot, &expired)?;
    assert_eq!(expired.status(), CurrentAcceptanceStatus::Unacceptable);
    assert!(
        expired
            .reasons()
            .contains(&CurrentAcceptanceReason::ExpiredDecision)
    );
    let revoked = CurrentReleaseCriteria {
        release_verification: Some(CurrentReleaseVerification {
            request: release.0,
            verification: fixture.revoked_release,
        }),
        runtime: None,
        ..criteria
    };
    let revoked = evaluate_current_decision_acceptance(&opened, &revoked_snapshot, &revoked)?;
    assert_eq!(revoked.status(), CurrentAcceptanceStatus::Unacceptable);
    assert!(
        revoked
            .reasons()
            .contains(&CurrentAcceptanceReason::Verification(
                VerificationObject::Release(fixture.release.record_digest()),
                eqm_engine::VerificationReason::RejectedDimension(
                    eqm_engine::VerificationDimension::Revocation
                ),
            ))
    );
    let changed_authority = CurrentReleaseCriteria {
        authority: fixture
            .replacement
            .evaluator_receipt()
            .ok_or("changed authority")?,
        runtime: None,
        ..criteria
    };
    let changed =
        evaluate_current_decision_acceptance(&opened, &original_snapshot, &changed_authority)?;
    assert_eq!(changed.status(), CurrentAcceptanceStatus::Unacceptable);
    assert!(
        changed
            .reasons()
            .contains(&CurrentAcceptanceReason::TrustChanged)
    );
    assert_eq!(opened.decision().bytes(), replay.bytes());
    let mut unsupported = evaluator.clone();
    unsupported.version = eqm_domain::SelectorText::new("unavailable-archived-build")?;
    assert!(matches!(
        replay_historical_decision(&opened, fixture.graph, prepared_history(), &unsupported),
        Err(HistoricalReplayError::UnsupportedEvaluator)
    ));
    assert!(matches!(
        recheck(fixture.request, true),
        Err(HistoricalReplayError::DifferentReceipt)
    ));
    let material = historical
        .verification()
        .iter()
        .flat_map(|entry| entry.material())
        .find(|value| value.digest() != installed_runtime.digest())
        .ok_or("retained verification material")?;
    for raw in [material.digest(), receipt] {
        let object_path = repository.join(".eqm/store/objects").join(raw.to_string());
        let held_object = repository.join("held-verification-original");
        std::fs::rename(&object_path, &held_object)?;
        let missing = reader.freeze_archived_decision_inputs(&opened, archived_request()?);
        std::fs::rename(held_object, object_path)?;
        assert!(matches!(
            missing,
            Err(FreezeEvaluationError::Verification(_))
        ));
    }
    let runtime_path = repository
        .join(".eqm/store/objects")
        .join(installed_runtime.digest().to_string());
    let held_runtime = repository.join("held-runtime-original");
    std::fs::rename(&runtime_path, &held_runtime)?;
    let missing_historical = reader.freeze_archived_decision_inputs(&opened, archived_request()?);
    std::fs::rename(&held_runtime, &runtime_path)?;
    assert!(matches!(
        missing_historical,
        Err(FreezeEvaluationError::Supporting(
            SupportingRecordError::Object(_)
        ))
    ));
    drop(reader);
    let mut writer = StoreEvidenceIndex::open(&store)?;
    std::fs::rename(&runtime_path, &held_runtime)?;
    let missing = writer.freeze_evaluation_inputs(request()?);
    std::fs::rename(held_runtime, runtime_path)?;
    assert!(matches!(
        missing,
        Err(FreezeEvaluationError::Supporting(
            SupportingRecordError::Object(_)
        ))
    ));
    assert_eq!(frozen.supporting()[0].bytes(), fixture.runtime.1);
    let rejected_case = eqm_domain::LogicalCaseId::new("case.unselected_fixture")?;
    let rejected_attempt = eqm_domain::AttemptId::new("attempt.unselected_fixture")?;
    let rejected_lineage =
        eqm_domain::EvidenceLineage::from_parts(eqm_domain::EvidenceLineageParts {
            plan: Some(first_lineage.plan().clone()),
            campaign: Some(first_lineage.campaign().clone()),
            run: Some(first_lineage.run().clone()),
            logical_case: Some(rejected_case.clone()),
            attempt: Some(rejected_attempt.clone()),
        })?;
    let rejected_execution = eqm_domain::EvidenceExecution::new(
        rejected_lineage.run().clone(),
        rejected_case,
        vec![rejected_attempt],
    )?;
    let mut rejected_record = original.record().clone();
    let EvidencePayloadV2Dto::Test { execution } = &mut rejected_record.payload else {
        return Err("fixture executable evidence".into());
    };
    execution.attempts[0].message = Some("unselected fixture case".to_owned());
    let rejected_record = super::seal(rejected_record)?;
    let rejected = eqm_application::admit_evidence_bytes(
        rejected_record.raw_bytes(),
        &rejected_lineage,
        &rejected_execution,
        fixture.context,
    )?;
    let rejected_original = install(&store, rejected.raw_bytes())?;
    writer.commit_original(&rejected_original, &rejected)?;
    let captured_rejections = writer.freeze_evaluation_inputs(request()?)?;
    let mut extra = both_deliveries[0];
    extra.delivery.admitted = fixture.reencoded;
    let mut rejected_delivery = both_deliveries[0];
    rejected_delivery.delivery.admitted = &rejected;
    let rejected_deliveries = [
        both_deliveries[0],
        both_deliveries[1],
        extra,
        rejected_delivery,
    ];
    let mut rejection_requests = facets();
    rejection_requests.insert(
        coordinate.clone(),
        Some(AdmittedFacetRequest {
            deliveries: &rejected_deliveries,
            ..facet()
        }),
    );
    let with_rejections = evaluate_decision_snapshot(
        fixture.graph,
        prepare_frozen_participant_inputs(
            &captured_rejections,
            rejection_requests,
            trust,
            verification(&reports),
        )?,
        None,
    )?;
    let rejections = PreparedDecisionQuery::from_snapshot(&with_rejections)?;
    let explanation = rejections
        .explain(obligation)
        .result
        .ok_or("rejection explanation")?;
    let campaign = &explanation.assessment["campaign"];
    let semantic = rejected.semantic_identity().to_string();
    let raw = rejected.raw_identity().to_string();
    let source_report = campaign["matching"]
        .as_array()
        .ok_or("campaign matching")?
        .iter()
        .find(|source| {
            source["rejected"].as_array().is_some_and(|entries| {
                entries.iter().any(|entry| {
                    entry["result"] == semantic
                        && entry["axes"].as_array().is_some_and(|axes| {
                            axes.iter().any(|axis| axis["kind"] == "logical_case")
                        })
                })
            })
        })
        .ok_or("saved rejection source and axes")?;
    assert_eq!(
        source_report["source"]["specification"],
        rejected_delivery.delivery.evidence_spec_id.as_str()
    );
    let raw_provenance = campaign["deliveries"]
        .as_array()
        .ok_or("campaign deliveries")?
        .iter()
        .find(|delivery| delivery["raw"] == raw && delivery["semantic"] == semantic)
        .ok_or("saved rejected original provenance")?;
    assert_eq!(
        raw_provenance["provenance"],
        rejected_delivery.delivery.provenance.as_str()
    );
    let fixture_connection =
        rusqlite::Connection::open(repository.join(".eqm/store/index/evidence.sqlite3"))?;
    assert_eq!(
        fixture_connection.execute(
            "DELETE FROM main.verification_material WHERE receipt_digest = ?1 AND material_digest =
             (SELECT material_digest FROM main.verification_material WHERE receipt_digest = ?1 ORDER BY material_digest LIMIT 1)",
            [receipt.as_digest().as_bytes().as_slice()],
        )?,
        1
    );
    assert!(matches!(
        writer.freeze_evaluation_inputs(request()?),
        Err(FreezeEvaluationError::Verification(
            eqm_application::storage::sqlite::VerificationReceiptError::WrongContext
        ))
    ));
    Ok(())
}
