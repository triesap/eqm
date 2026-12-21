//! Read-only MCP view over one prepared application workspace and decision.

use eqm_application::PolicySelectionRequest;
use eqm_application::PreparedSession;
use eqm_application::query::{
    DevelopmentDecisionError, PreparedDevelopmentDecision, prepare_development_decision,
};
use eqm_domain::{RepoPath, Sha256Digest};
use eqm_engine::FinalizedWorkspaceGraph;
use std::collections::BTreeMap;
use std::path::Path;

/// Holds the same workspace and development evaluation for the life of the transport.
pub struct PreparedMcpSession<'a> {
    workspace: &'a PreparedSession,
    decision: Result<PreparedDevelopmentDecision<'a>, DevelopmentDecisionError>,
}

impl<'a> PreparedMcpSession<'a> {
    /// Captures the application's read-only development decision once. A
    /// workspace without a valid decision still supports authority inspection.
    #[must_use]
    pub fn new(workspace: &'a PreparedSession, selection: &PolicySelectionRequest) -> Self {
        Self {
            workspace,
            decision: prepare_development_decision(workspace, selection),
        }
    }

    /// Adapts a decision already prepared by the host without reopening evidence.
    #[must_use]
    pub fn from_decision(decision: PreparedDevelopmentDecision<'a>) -> Self {
        Self {
            workspace: decision.workspace(),
            decision: Ok(decision),
        }
    }

    /// Borrows the exact shared application session used for preparation.
    #[must_use]
    pub const fn workspace(&self) -> &'a PreparedSession {
        self.workspace
    }

    /// Borrows the captured decision or its original preparation error.
    pub fn decision(&self) -> Result<&PreparedDevelopmentDecision<'a>, &DevelopmentDecisionError> {
        self.decision.as_ref()
    }

    /// Returns the canonical repository root for confined adapter reads.
    #[must_use]
    pub fn repository_root(&self) -> &Path {
        self.workspace.repository_root()
    }

    /// Returns the finalized immutable semantic graph.
    #[must_use]
    pub const fn finalized(&self) -> &'a FinalizedWorkspaceGraph {
        self.workspace.finalized()
    }

    /// Returns authoritative semantic source locations.
    #[must_use]
    pub const fn source_map(&self) -> &'a BTreeMap<Box<str>, RepoPath> {
        self.workspace.source_map()
    }

    /// Returns the exact canonical workspace digest.
    #[must_use]
    pub const fn workspace_digest(&self) -> Sha256Digest {
        self.workspace.workspace_digest()
    }
}
