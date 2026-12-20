//! Same-session preparation of independently declared expected selections.
use crate::PreparedObligations;
use crate::authority::ProtectedWaiverApproval;
use eqm_domain::{
    ExpectedSelectionManifestDigest, ObligationDigest, Sha256Digest, TrustConfigurationDigest,
};
use eqm_engine::{
    EvaluationMode, ExpectedSelectionBindingError, ExpectedSelectionMap, FinalizedWorkspaceGraph,
    ObligationKey, RequiredUniverse, bind_expected_selections,
};
use eqm_manifest::{
    CanonicalizationError, canonicalize_binding_v2, canonicalize_evidence_spec_v2,
    canonicalize_expected_selection_v2,
};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Checked pre-result universe and exact per-manifest semantic identities.
/// This is not evidence verification, outcome evaluation or release authorization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedExpectedSelections {
    universe: RequiredUniverse,
    digests: BTreeMap<ObligationKey, Vec<ExpectedSelectionManifestDigest>>,
    evaluator_receipt: Option<Sha256Digest>,
    trust_configuration: Option<TrustConfigurationDigest>,
    waiver_approvals: BTreeMap<ObligationDigest, Vec<ProtectedWaiverApproval>>,
}
impl PreparedExpectedSelections {
    /// Exact universe with expectations bound into private context.
    #[must_use]
    pub const fn universe(&self) -> &RequiredUniverse {
        &self.universe
    }
    /// Independent manifest identities, ordered by canonical semantic digest.
    #[must_use]
    pub const fn digests(&self) -> &BTreeMap<ObligationKey, Vec<ExpectedSelectionManifestDigest>> {
        &self.digests
    }

    pub(crate) const fn evaluator_receipt(&self) -> Option<Sha256Digest> {
        self.evaluator_receipt
    }

    pub(crate) const fn trust_configuration(&self) -> Option<TrustConfigurationDigest> {
        self.trust_configuration
    }

    pub(crate) const fn waiver_approvals(
        &self,
    ) -> &BTreeMap<ObligationDigest, Vec<ProtectedWaiverApproval>> {
        &self.waiver_approvals
    }
}
/// Preparation fails without using observed results as a fallback.
#[derive(Debug)]
pub enum ExpectedSelectionPreparationError {
    /// A graph other than the prepared immutable graph was supplied.
    Graph,
    /// A development claim attempted a protected-only choice of alternative.
    UnprotectedAlternative,
    /// Obligations did not pass the configured protected graph provider.
    ProtectedGraph,
    /// Candidate expectations differ from protected frozen authority.
    CandidateMismatch,
    /// Local binding/specification semantic identity differs from actual graph.
    Component,
    /// Pure coordinate/specification association failed.
    Binding(ExpectedSelectionBindingError),
    /// Semantic projection failed.
    Canonicalization(CanonicalizationError),
}
impl Display for ExpectedSelectionPreparationError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "expected selection preparation failed: {self:?}")
    }
}
impl Error for ExpectedSelectionPreparationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Binding(e) => Some(e),
            Self::Canonicalization(e) => Some(e),
            Self::Graph
            | Self::UnprotectedAlternative
            | Self::ProtectedGraph
            | Self::CandidateMismatch
            | Self::Component => None,
        }
    }
}
/// Freezes expected cases independently of results using the same prepared graph.
/// Protected modes reuse the expectations frozen with baseline authority.
/// Candidate claims are checked against that immutable map. Missing coordinates remain visibly unresolved
/// in expected-aware evaluation. No file reload, clock capture or execution occurs.
pub fn prepare_expected_selections(
    graph: &FinalizedWorkspaceGraph,
    prepared: &PreparedObligations<'_>,
    claims: Option<ExpectedSelectionMap>,
) -> Result<PreparedExpectedSelections, ExpectedSelectionPreparationError> {
    if !prepared.universe().matches_graph(graph) {
        return Err(ExpectedSelectionPreparationError::Graph);
    }
    if prepared.selection().mode() != EvaluationMode::Development
        && prepared.evaluator_receipt().is_none()
    {
        return Err(ExpectedSelectionPreparationError::ProtectedGraph);
    }
    if prepared.selection().mode() == EvaluationMode::Development
        && claims.as_ref().is_some_and(|map| {
            map.values()
                .flatten()
                .any(|manifest| !manifest.alternatives().is_empty())
        })
    {
        return Err(ExpectedSelectionPreparationError::UnprotectedAlternative);
    }
    // Validate supplied claims before capability lookup; validation grants no authority.
    let claims = claims
        .map(|claims| freeze_expected_selections(graph, prepared.universe(), claims))
        .transpose()?;
    if prepared.selection().mode() == EvaluationMode::Development {
        match claims {
            Some(value) => Ok(value),
            None => freeze_expected_selections(graph, prepared.universe(), BTreeMap::new()),
        }
    } else {
        let protected = prepared
            .protected_expected_selections
            .as_ref()
            .ok_or(ExpectedSelectionPreparationError::ProtectedGraph)?;
        if claims.as_ref().is_some_and(|claims| claims != protected) {
            return Err(ExpectedSelectionPreparationError::CandidateMismatch);
        }
        let receipt = prepared
            .evaluator_receipt()
            .ok_or(ExpectedSelectionPreparationError::ProtectedGraph)?;
        let mut selection = protected.clone();
        selection.evaluator_receipt = Some(receipt.digest());
        selection.trust_configuration = Some(receipt.trust_configuration());
        for approval in receipt.waiver_approvals() {
            let declaration = approval.waiver();
            let key = (declaration.id().clone(), declaration.revision());
            if graph.graph().waivers().get(&key) == Some(declaration) {
                selection
                    .waiver_approvals
                    .entry(approval.obligation())
                    .or_default()
                    .push(approval.clone());
            }
        }
        Ok(selection)
    }
}

pub(crate) fn freeze_expected_selections(
    graph: &FinalizedWorkspaceGraph,
    universe: &RequiredUniverse,
    mut selections: ExpectedSelectionMap,
) -> Result<PreparedExpectedSelections, ExpectedSelectionPreparationError> {
    // Association validation precedes component identity; pure binding returns no trust.
    bind_expected_selections(universe.clone(), selections.clone())
        .map_err(ExpectedSelectionPreparationError::Binding)?;
    let mut digests = BTreeMap::new();
    for (key, manifests) in &mut selections {
        let mut ordered = Vec::new();
        for manifest in manifests.drain(..) {
            let source = manifest.source();
            let binding = graph
                .graph()
                .bindings()
                .get(&source.binding)
                .ok_or(ExpectedSelectionPreparationError::Component)?;
            let specification = binding
                .evidence()
                .get(&source.specification)
                .ok_or(ExpectedSelectionPreparationError::Component)?;
            let binding_digest = canonicalize_binding_v2(binding)
                .map_err(ExpectedSelectionPreparationError::Canonicalization)?
                .digest();
            let spec_digest = canonicalize_evidence_spec_v2(specification)
                .map_err(ExpectedSelectionPreparationError::Canonicalization)?
                .digest();
            if source.binding_digest != binding_digest || source.specification_digest != spec_digest
            {
                return Err(ExpectedSelectionPreparationError::Component);
            }
            let digest = canonicalize_expected_selection_v2(&manifest)
                .map_err(ExpectedSelectionPreparationError::Canonicalization)?
                .digest();
            ordered.push((digest, manifest));
        }
        ordered.sort_by_key(|(digest, _)| *digest);
        digests.insert(
            key.clone(),
            ordered.iter().map(|(digest, _)| *digest).collect(),
        );
        *manifests = ordered.into_iter().map(|(_, manifest)| manifest).collect();
    }
    let universe = bind_expected_selections(universe.clone(), selections)
        .map_err(ExpectedSelectionPreparationError::Binding)?;
    Ok(PreparedExpectedSelections {
        universe,
        digests,
        evaluator_receipt: None,
        trust_configuration: None,
        waiver_approvals: BTreeMap::new(),
    })
}
