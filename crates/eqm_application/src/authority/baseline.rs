//! Complete, candidate-independent projection of loaded baseline authority.

use super::{AuthorityError, AuthorityRequest, BaselineExpectations};
use crate::expected_selection::{PreparedExpectedSelections, freeze_expected_selections};
use crate::obligation_identity::prepare_obligation_identities;
use crate::provenance::canonical_selected_policy;
use crate::selection::{
    PolicySelectionRequest, PreparedObligations, prepare_obligations_from_authority_request,
};
use eqm_domain::{AuthorityDigest, RequirementScenarioBindings};
use eqm_engine::{AuthorityOrigin, ExpectedSelectionMap, FinalizedWorkspaceGraph};
use eqm_manifest::{
    canonicalize_contract_v2, canonicalize_graph_v2, canonicalize_participation_v2,
    canonicalize_scope_bindings_v2,
};
use std::collections::BTreeSet;

/// One baseline response loaded through an operator-owned capability.
///
/// The selected policy, scopes and evidence mappings all accompany the same
/// immutable graph. These inputs are checked against the configured digests
/// before candidate evaluation can use them.
#[derive(Clone)]
pub struct BaselineMaterial<'a> {
    /// Independently loaded source of protected definitions.
    pub graph: &'a FinalizedWorkspaceGraph,
    /// Independently selected policy, revisions and profile values.
    pub selection: PolicySelectionRequest,
    /// Exact protected scenario associations.
    pub scope_bindings: &'a RequirementScenarioBindings,
    /// Explicit association of expected manifests to obligation coordinates.
    pub expected_selections: ExpectedSelectionMap,
}

/// Projects baseline material for an operator to pin independently.
///
/// Computing these expectations grants no protected provenance. The same
/// projection is verified at evaluation time against preconfigured authority.
pub fn project_baseline_expectations(
    request: AuthorityRequest,
    origin: AuthorityOrigin,
    material: &BaselineMaterial<'_>,
) -> Result<BaselineExpectations, AuthorityError> {
    prepare_baseline(request, origin, material).map(|(_, _, projection)| projection)
}

pub(super) fn prepare_baseline<'a>(
    request: AuthorityRequest,
    origin: AuthorityOrigin,
    material: &BaselineMaterial<'a>,
) -> Result<
    (
        PreparedObligations<'a>,
        PreparedExpectedSelections,
        BaselineExpectations,
    ),
    AuthorityError,
> {
    // A scope included with the selection is a second declaration and must
    // agree with the dedicated map before either one reaches derivation.
    if material
        .selection
        .scope_bindings()
        .is_some_and(|scope| scope != material.scope_bindings)
        || material
            .expected_selections
            .keys()
            .any(|key| key.release_context.is_some() || key.release_record_digest.is_some())
    {
        return Err(AuthorityError::Invalid);
    }
    // Baseline pins are reusable. A release record belongs to the consuming
    // evaluation and is attached only after these expectations match the pin.
    let (prepared, expected) =
        prepare_material(request.with_release_context(None), origin, material)?;
    let graph = material.graph.graph();
    let graph_digest = canonicalize_graph_v2(graph)
        .map_err(|_| AuthorityError::Invalid)?
        .digest();
    let contract = canonicalize_contract_v2(graph)
        .map_err(|_| AuthorityError::Invalid)?
        .digest();
    let policy_selection = canonical_selected_policy(graph, prepared.selection())
        .map_err(|_| AuthorityError::Invalid)?
        .digest();
    let scope = canonicalize_scope_bindings_v2(material.scope_bindings)
        .map_err(|_| AuthorityError::Invalid)?
        .digest();
    let participation = graph
        .participation()
        .values()
        .map(|rule| canonicalize_participation_v2(rule).map(|projection| projection.digest()))
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(|_| AuthorityError::Invalid)?;
    let evidence_selections = expected.digests().values().flatten().copied().collect();
    let mut associations = BTreeSet::new();
    if !expected.digests().is_empty() {
        let identities = prepare_obligation_identities(material.graph, &expected)
            .map_err(|_| AuthorityError::Invalid)?;
        for key in expected.digests().keys() {
            // The canonical obligation identity includes both the coordinate
            // and the sorted, exact manifest identities assigned to it.
            let identity = identities
                .identities()
                .get(key)
                .ok_or(AuthorityError::Invalid)?;
            associations.insert(identity.digest().to_string());
        }
    }
    let bytes = serde_json::to_vec(&(
        "eqm:protected-baseline:v1",
        graph_digest.to_string(),
        contract.to_string(),
        policy_selection.to_string(),
        scope.to_string(),
        participation
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        associations,
    ))
    .map_err(|_| AuthorityError::Invalid)?;
    let projection = BaselineExpectations {
        authority: AuthorityDigest::hash_content(&bytes),
        contract,
        participation,
        policy_selection,
        scope,
        evidence_selections,
    };
    Ok((prepared, expected, projection))
}

pub(super) fn prepare_material<'a>(
    request: AuthorityRequest,
    origin: AuthorityOrigin,
    material: &BaselineMaterial<'a>,
) -> Result<(PreparedObligations<'a>, PreparedExpectedSelections), AuthorityError> {
    let selection = material
        .selection
        .clone()
        .with_origin(origin)
        .with_scope_bindings(material.scope_bindings.clone());
    let prepared = prepare_obligations_from_authority_request(material.graph, &selection, request)
        .map_err(|_| AuthorityError::Invalid)?;
    let expected = material
        .expected_selections
        .iter()
        .map(|(key, manifests)| {
            let mut key = key.clone();
            key.release_context = request.release_context();
            key.release_record_digest = request.release_record_reference();
            (key, manifests.clone())
        })
        .collect();
    let expected = freeze_expected_selections(material.graph, prepared.universe(), expected)
        .map_err(|_| AuthorityError::Invalid)?;
    Ok((prepared, expected))
}
