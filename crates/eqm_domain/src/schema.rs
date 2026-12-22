//! Exact-current schema and tool version identities.

use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::str::FromStr;

const SCHEMA_BASE: &str = "https://raw.githubusercontent.com/triesap/eqm/master/schemas";

/// The public repository directory that owns a schema document.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum SchemaGroup {
    /// Authored workspace and authority manifests.
    Manifest,
    /// Runtime, evidence, adapter, and report protocol documents.
    Protocol,
}

impl SchemaGroup {
    /// Returns the stable repository path component.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manifest => "manifest",
            Self::Protocol => "protocol",
        }
    }
}

/// An explicitly versioned EQM schema namespace.
///
/// `V1` stays the current authored and protocol contract; `V2` is the
/// incompatible successor namespace. A URI always carries the version
/// explicitly, so no consumer has to guess it from a floating alias.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum SchemaVersion {
    /// Version 1.
    V1,
    /// Version 2.
    V2,
}

impl SchemaVersion {
    /// The version that the current authored and protocol contract uses.
    pub const CURRENT: Self = Self::V1;

    /// Every coordinated version in ascending order.
    pub const ALL: [Self; 2] = [Self::V1, Self::V2];

    /// Returns the URI path component.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "v1",
            Self::V2 => "v2",
        }
    }
}

impl Display for SchemaVersion {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for SchemaVersion {
    type Err = SchemaParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|version| version.as_str() == value)
            .ok_or(SchemaParseError::UnsupportedSchemaVersion)
    }
}

/// A closed EQM schema document kind.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum SchemaKind {
    /// Workspace configuration.
    Workspace,
    /// Capability authority.
    Capability,
    /// Journey authority.
    Journey,
    /// Surface authority.
    Surface,
    /// Fragment authority.
    Fragment,
    /// Target binding authority.
    Binding,
    /// Declared compatibility-cohort authority (v2).
    Cohort,
    /// Policy authority.
    Policy,
    /// Profile authority.
    Profile,
    /// Declared external provider authority (v2).
    Provider,
    /// Runner authority.
    Runner,
    /// Waiver authority.
    Waiver,
    /// Import and adapter lock.
    Lock,
    /// Capability-participation rule authority (v2).
    Participation,
    /// Shared comparison-context wire document (v2).
    ComparisonContext,
    /// Structured public command failure (v2).
    CommandFailure,
    /// Command-specific public result envelope (v2).
    CommandResult,
    /// Role-bearing scenario occurrence authority (v2).
    Scenario,
    /// Finalized semantic graph projection.
    SemanticGraph,
    /// Exact multi-participant subject manifest (v2).
    SubjectManifest,
    /// Common result envelope.
    Result,
    /// Public diagnostic.
    Diagnostic,
    /// Structured MCP JSON-RPC error response.
    McpError,
    /// Normalized test result.
    TestResult,
    /// Immutable evidence result.
    EvidenceResult,
    /// Adapter inventory.
    Inventory,
    /// Runtime exposure facts.
    RuntimeFacts,
    /// Exact v2 release authorization request or record.
    ReleaseAuthorization,
    /// Exact v2 context for a release evaluation phase.
    ReleaseEvaluationContext,
    /// Exact v2 release promotion receipt.
    ReleasePromotionReceipt,
    /// Exact v2 transformation provenance payload.
    ArtifactTransformation,
    /// Exact release record.
    ReleaseRecord,
    /// EQM attestation predicate.
    Attestation,
    /// Adapter request.
    AdapterRequest,
    /// Adapter response.
    AdapterResponse,
    /// Explicit post-acquisition verification report (v2).
    VerificationResult,
}

impl SchemaKind {
    const fn default_version(self) -> SchemaVersion {
        match self {
            Self::ReleaseAuthorization
            | Self::ReleaseEvaluationContext
            | Self::ReleasePromotionReceipt
            | Self::ArtifactTransformation => SchemaVersion::V2,
            _ => SchemaVersion::CURRENT,
        }
    }

    const fn supports_version(self, version: SchemaVersion) -> bool {
        !matches!(
            (self, version),
            (
                Self::ReleaseAuthorization
                    | Self::ReleaseEvaluationContext
                    | Self::ReleasePromotionReceipt
                    | Self::ArtifactTransformation,
                SchemaVersion::V1
            )
        )
    }

    /// Every accepted kind in stable lexical-identity order.
    pub const ALL: [Self; 36] = [
        Self::AdapterRequest,
        Self::AdapterResponse,
        Self::ArtifactTransformation,
        Self::Attestation,
        Self::Binding,
        Self::Capability,
        Self::Cohort,
        Self::CommandFailure,
        Self::CommandResult,
        Self::ComparisonContext,
        Self::Diagnostic,
        Self::EvidenceResult,
        Self::Fragment,
        Self::Inventory,
        Self::Journey,
        Self::Lock,
        Self::McpError,
        Self::Participation,
        Self::Policy,
        Self::Profile,
        Self::Provider,
        Self::ReleaseAuthorization,
        Self::ReleaseEvaluationContext,
        Self::ReleasePromotionReceipt,
        Self::ReleaseRecord,
        Self::Result,
        Self::Runner,
        Self::RuntimeFacts,
        Self::Scenario,
        Self::SemanticGraph,
        Self::SubjectManifest,
        Self::Surface,
        Self::TestResult,
        Self::VerificationResult,
        Self::Waiver,
        Self::Workspace,
    ];

    /// Returns the exact final URI path component.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Capability => "capability",
            Self::Journey => "journey",
            Self::Surface => "surface",
            Self::Fragment => "fragment",
            Self::Binding => "binding",
            Self::Cohort => "cohort",
            Self::Policy => "policy",
            Self::Profile => "profile",
            Self::Provider => "provider",
            Self::Runner => "runner",
            Self::Waiver => "waiver",
            Self::Lock => "lock",
            Self::Participation => "participation",
            Self::ComparisonContext => "comparison-context",
            Self::CommandFailure => "command-failure",
            Self::CommandResult => "command-result",
            Self::Scenario => "scenario",
            Self::SemanticGraph => "semantic-graph",
            Self::SubjectManifest => "subject-manifest",
            Self::Result => "result",
            Self::Diagnostic => "diagnostic",
            Self::McpError => "mcp-error",
            Self::TestResult => "test-result",
            Self::EvidenceResult => "evidence-result",
            Self::Inventory => "inventory",
            Self::RuntimeFacts => "runtime-facts",
            Self::ReleaseAuthorization => "release-authorization",
            Self::ReleaseEvaluationContext => "release-evaluation-context",
            Self::ReleasePromotionReceipt => "release-promotion-receipt",
            Self::ArtifactTransformation => "artifact-transformation",
            Self::ReleaseRecord => "release-record",
            Self::Attestation => "attestation",
            Self::AdapterRequest => "adapter-request",
            Self::AdapterResponse => "adapter-response",
            Self::VerificationResult => "verification-result",
        }
    }

    /// Returns the repository directory that owns this schema kind.
    #[must_use]
    pub const fn group(self) -> SchemaGroup {
        match self {
            Self::Workspace
            | Self::Capability
            | Self::Journey
            | Self::Surface
            | Self::Fragment
            | Self::Binding
            | Self::Cohort
            | Self::Policy
            | Self::Profile
            | Self::Provider
            | Self::Runner
            | Self::Waiver
            | Self::Lock
            | Self::Participation
            | Self::Scenario => SchemaGroup::Manifest,
            Self::SemanticGraph
            | Self::SubjectManifest
            | Self::ComparisonContext
            | Self::CommandFailure
            | Self::CommandResult
            | Self::Result
            | Self::Diagnostic
            | Self::McpError
            | Self::TestResult
            | Self::EvidenceResult
            | Self::Inventory
            | Self::RuntimeFacts
            | Self::ReleaseAuthorization
            | Self::ReleaseEvaluationContext
            | Self::ReleasePromotionReceipt
            | Self::ArtifactTransformation
            | Self::ReleaseRecord
            | Self::Attestation
            | Self::AdapterRequest
            | Self::VerificationResult
            | Self::AdapterResponse => SchemaGroup::Protocol,
        }
    }
}

impl Display for SchemaKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for SchemaKind {
    type Err = SchemaParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == value)
            .ok_or(SchemaParseError::UnsupportedSchemaKind)
    }
}

/// An exact EQM schema URI qualified by an explicit version.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SchemaUri {
    kind: SchemaKind,
    version: SchemaVersion,
}

impl SchemaUri {
    /// Creates the URI in the default version for this kind.
    #[must_use]
    pub const fn new(kind: SchemaKind) -> Self {
        Self::versioned(kind, kind.default_version())
    }

    /// Creates an explicit-version URI for a closed schema kind.
    ///
    /// # Panics
    ///
    /// Panics if the kind is unavailable in the requested version. Use
    /// [`Self::try_versioned`] for runtime inputs.
    #[must_use]
    pub const fn versioned(kind: SchemaKind, version: SchemaVersion) -> Self {
        assert!(
            kind.supports_version(version),
            "schema kind is unavailable in the requested version"
        );
        Self { kind, version }
    }

    /// Checks an explicit kind and version without changing either.
    pub const fn try_versioned(
        kind: SchemaKind,
        version: SchemaVersion,
    ) -> Result<Self, SchemaParseError> {
        if kind.supports_version(version) {
            Ok(Self { kind, version })
        } else {
            Err(SchemaParseError::UnsupportedSchemaVersion)
        }
    }

    /// Returns the document kind.
    #[must_use]
    pub const fn kind(self) -> SchemaKind {
        self.kind
    }

    /// Returns the coordinated version.
    #[must_use]
    pub const fn version(self) -> SchemaVersion {
        self.version
    }
}

impl Display for SchemaUri {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{SCHEMA_BASE}/{version}/{group}/{kind}.schema.json",
            version = self.version.as_str(),
            group = self.kind.group().as_str(),
            kind = self.kind.as_str(),
        )
    }
}

impl FromStr for SchemaUri {
    type Err = SchemaParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        for version in SchemaVersion::ALL {
            for kind in SchemaKind::ALL {
                let Ok(uri) = Self::try_versioned(kind, version) else {
                    continue;
                };
                if uri.to_string() == value {
                    return Ok(uri);
                }
            }
        }
        Err(SchemaParseError::InvalidSchemaUri)
    }
}

/// The exact EQM tool version accepted by this build.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ToolVersion;

impl ToolVersion {
    /// The executing build's version.
    pub const CURRENT: Self = Self;

    /// Returns the exact package version compiled into this crate.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }
}

impl Display for ToolVersion {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ToolVersion {
    type Err = SchemaParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == Self::CURRENT.as_str() {
            Ok(Self::CURRENT)
        } else {
            Err(SchemaParseError::UnsupportedToolVersion)
        }
    }
}

/// Failure to parse an exact-current schema or tool identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchemaParseError {
    /// The URI prefix, structure, or suffix is invalid.
    InvalidSchemaUri,
    /// The schema document kind is outside the coordinated set.
    UnsupportedSchemaKind,
    /// The schema version is unrecognized or unavailable for the kind.
    UnsupportedSchemaVersion,
    /// The tool version does not equal the executing build.
    UnsupportedToolVersion,
}

impl Display for SchemaParseError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidSchemaUri => "invalid EQM schema URI",
            Self::UnsupportedSchemaKind => "unsupported EQM schema kind",
            Self::UnsupportedSchemaVersion => "unsupported EQM schema version",
            Self::UnsupportedToolVersion => "unsupported EQM tool version",
        })
    }
}

impl Error for SchemaParseError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_default_schema_round_trips() {
        for kind in SchemaKind::ALL {
            let uri = SchemaUri::new(kind);
            assert_eq!(uri.to_string().parse(), Ok(uri));
            assert_eq!(uri.kind(), kind);
            if kind != SchemaKind::ReleaseEvaluationContext
                && kind != SchemaKind::ReleaseAuthorization
                && kind != SchemaKind::ReleasePromotionReceipt
                && kind != SchemaKind::ArtifactTransformation
            {
                assert_eq!(uri.version(), SchemaVersion::V1);
            }
        }
    }

    #[test]
    fn every_supported_explicit_version_schema_round_trips() {
        for version in SchemaVersion::ALL {
            for kind in SchemaKind::ALL {
                let Ok(uri) = SchemaUri::try_versioned(kind, version) else {
                    continue;
                };
                assert_eq!(SchemaUri::versioned(kind, version), uri);
                assert_eq!(uri.to_string().parse(), Ok(uri));
                assert_eq!(uri.kind(), kind);
                assert_eq!(uri.version(), version);
                assert!(uri.to_string().contains(&format!("/{version}/")));
            }
        }
        assert_ne!(
            SchemaUri::versioned(SchemaKind::EvidenceResult, SchemaVersion::V2).to_string(),
            SchemaUri::new(SchemaKind::EvidenceResult).to_string()
        );
    }

    #[test]
    fn release_evaluation_context_has_only_a_v2_uri() {
        const KIND: SchemaKind = SchemaKind::ReleaseEvaluationContext;
        const DEFAULT: SchemaUri = SchemaUri::new(KIND);
        const EXPLICIT: SchemaUri = SchemaUri::versioned(KIND, SchemaVersion::V2);
        assert_eq!(DEFAULT, EXPLICIT);
        assert_eq!(DEFAULT.version(), SchemaVersion::V2);
        assert_eq!(
            SchemaUri::try_versioned(KIND, SchemaVersion::V2),
            Ok(EXPLICIT)
        );
        assert_eq!(
            SchemaUri::try_versioned(KIND, SchemaVersion::V1),
            Err(SchemaParseError::UnsupportedSchemaVersion)
        );
        assert_eq!(
            EXPLICIT
                .to_string()
                .replace("/v2/", "/v1/")
                .parse::<SchemaUri>(),
            Err(SchemaParseError::InvalidSchemaUri)
        );
    }

    #[test]
    #[should_panic(expected = "schema kind is unavailable in the requested version")]
    fn infallible_constructor_rejects_an_explicit_v1_release_evaluation_context() {
        let _ = SchemaUri::versioned(SchemaKind::ReleaseEvaluationContext, SchemaVersion::V1);
    }

    #[test]
    fn malformed_foreign_old_and_future_schemas_fail_closed() {
        for value in [
            "",
            "http://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/workspace.schema.json",
            "https://example.com/triesap/eqm/master/schemas/v1/manifest/workspace.schema.json",
            "https://raw.githubusercontent.com/triesap/eqm/main/schemas/v1/manifest/workspace.schema.json",
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v0/manifest/workspace.schema.json",
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v3/manifest/workspace.schema.json",
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1.0/manifest/workspace.schema.json",
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/workspace.schema.json",
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/protocol/workspace.schema.json",
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/unknown.schema.json",
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/workspace.schema.json?x=1",
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/workspace.schema.json#x",
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/unknown.schema.json",
        ] {
            assert!(value.parse::<SchemaUri>().is_err(), "accepted {value}");
        }
    }

    #[test]
    fn schema_version_accepts_every_coordinated_version() {
        assert_eq!("v1".parse(), Ok(SchemaVersion::V1));
        assert_eq!("v2".parse(), Ok(SchemaVersion::V2));
        assert_eq!(SchemaVersion::CURRENT, SchemaVersion::V1);
        for value in ["", "1", "V1", "v0", "v3", "v1.0"] {
            assert_eq!(
                value.parse::<SchemaVersion>(),
                Err(SchemaParseError::UnsupportedSchemaVersion)
            );
        }
    }

    #[test]
    fn tool_version_is_exact_current() {
        let current = ToolVersion::CURRENT.as_str();
        assert_eq!(current.parse(), Ok(ToolVersion::CURRENT));
        for value in ["", "0.0.0", "999.0.0", "v0.1.0", "0.1"] {
            if value != current {
                assert_eq!(
                    value.parse::<ToolVersion>(),
                    Err(SchemaParseError::UnsupportedToolVersion)
                );
            }
        }
    }
}
