//! Portable wire projection of a concrete, non-authorizing acquisition plan.

use crate::{EvidenceSelectorDto, WireUint};
use eqm_domain::Sha256Digest;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A single argv value. Workspace paths are anchored to the plan's workspace.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum PlannedArgumentDto {
    /// Exact literal UTF-8 argument.
    Literal(String),
    /// One workspace-relative path argument.
    WorkspacePath(String),
    /// One typed selector that is encoded as compact JSON at launch.
    Selector(EvidenceSelectorDto),
}

/// Approved environment input kinds communicate how a value would be supplied.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum PlannedEnvironmentDto {
    /// An authored non-secret constant.
    Literal(String),
    /// Operator-configured search path reference.
    TrustedPath,
    /// Canonical locale.
    CanonicalLocale,
    /// UTC timezone.
    UtcTimezone,
}

/// One fully described invocation request, before any execution approval.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlannedInvocationDto {
    /// Exact binding and specification coordinate.
    pub selection: String,
    /// Requested target identifier.
    pub target: String,
    /// Runner definition identity.
    pub runner: String,
    /// Runner definition revision.
    pub runner_revision: WireUint,
    /// Requested backend.
    pub backend: String,
    /// Workspace-relative executable path.
    pub executable: String,
    /// Observed raw executable bytes, using SHA-256.
    pub executable_digest: String,
    /// Exact workspace-relative working directory.
    pub cwd: String,
    /// Typed, ordered argument values.
    pub argv: Vec<PlannedArgumentDto>,
    /// Exact evidence selector.
    pub selector: EvidenceSelectorDto,
    /// Exact requested case identities when the selector already names cases.
    pub expected_cases: Vec<String>,
    /// Explicit non-secret environment bindings.
    pub environment: BTreeMap<String, PlannedEnvironmentDto>,
    /// Opaque provider references by environment name.
    pub secret_references: BTreeMap<String, String>,
    /// Requested backend guarantees. Authorization stays independent.
    pub requested_guarantees: Vec<String>,
    /// Guarantees the available native backend can actually enforce.
    pub enforced_guarantees: Vec<String>,
    /// The native backend uses ordinary OS permissions and network access.
    pub ambient_access_requires_approval: bool,
    /// Requested time ceiling in milliseconds.
    pub timeout_ms: WireUint,
    /// Requested output byte ceiling per stream.
    pub max_output_bytes: WireUint,
    /// Requested concurrency ceiling.
    pub max_concurrency: WireUint,
    /// Exact workspace-relative result destination.
    pub result_path: String,
}

/// A selected invocation that could not be resolved through bounded reads.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanResolutionErrorDto {
    /// Exact failed selection.
    pub selection: String,
    /// Portable failure reason.
    pub reason: String,
}

/// Preview payload. Authority is a separate decision even for a complete plan.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AcquisitionPreviewDto {
    /// Workspace graph identity.
    pub workspace_digest: String,
    /// Exact selected policy, profile, scenario, unit, target and offline context.
    pub context_digest: String,
    /// Complete or partially identified invocations, ordered by selection.
    pub invocations: Vec<PlannedInvocationDto>,
    /// Explicitly unresolved invocations, ordered by selection.
    pub unresolved: Vec<PlanResolutionErrorDto>,
    /// Content identity for a complete preview, with no approval implication.
    pub plan_digest: Option<String>,
}

impl AcquisitionPreviewDto {
    /// Constructs a deterministic preview. Unresolved requests receive no plan digest.
    pub fn new(
        workspace: Sha256Digest,
        context: Sha256Digest,
        mut invocations: Vec<PlannedInvocationDto>,
        mut unresolved: Vec<PlanResolutionErrorDto>,
    ) -> Result<Self, serde_json::Error> {
        invocations.sort_unstable_by(|left, right| left.selection.cmp(&right.selection));
        unresolved.sort_unstable_by(|left, right| left.selection.cmp(&right.selection));
        let workspace_digest = workspace.to_string();
        let context_digest = context.to_string();
        let plan_digest = if unresolved.is_empty() {
            let fields = (
                "eqm:acquisition-preview:v1",
                &workspace_digest,
                &context_digest,
                &invocations,
            );
            Some(
                Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&fields)?).to_string(),
            )
        } else {
            None
        };
        Ok(Self {
            workspace_digest,
            context_digest,
            invocations,
            unresolved,
            plan_digest,
        })
    }
}
