//! Public protocol data transfer objects for EquivalenceMatrix.

#![forbid(unsafe_code)]

mod acquisition_plan;
mod adapter;
mod admission;
mod artifact_transformation;
mod attestation;
mod attestation_v2;
mod bounded_json;
mod canonical;
mod decision_changes;
mod decision_page;
mod decision_query;
mod evidence;
mod mcp_error;
pub mod query_v2;
mod records;
mod release_authorization;
mod release_evaluation_context;
mod release_promotion_receipt;
mod report;
mod results;
mod sarif;
mod schema;
pub mod schema_graph_v2;
mod strict;
pub mod v2;
mod wire;

pub use acquisition_plan::*;
pub use admission::{
    AdmittedEvidenceV2, EvidenceAdmissionContext, EvidenceAdmissionError, admit_evidence,
};
pub use bounded_json::{
    BoundedJsonError, bounded_json_size, is_output_limit, to_bounded_json, to_bounded_pretty_json,
};
pub use canonical::{
    CanonicalCollectionError, CanonicalSet, canonical_member_bytes, is_authored_nfc,
};
pub use decision_changes::{DecisionChangeSignalV2, DecisionGenerationV2};
pub use decision_page::*;
pub use decision_query::{
    DecisionAuthorityV2, DecisionEvaluatorV2, DecisionExplanation, DecisionFacetStateV2,
    DecisionFindings, DecisionInvocationV2, DecisionProvenance, DecisionQueryContextV2,
    DecisionQueryViewV2, DecisionSummary,
};
pub use mcp_error::{
    MCP_ERROR_SCHEMA, MCP_MAX_ID_BYTES, McpErrorResponseDto, McpFailureDataDto, McpJsonRpcVersion,
    McpResponseErrorDto,
};
pub use strict::{
    MAX_JSON_BYTES, StrictJsonError, from_slice as strict_from_slice,
    from_slice_limited as strict_from_slice_limited, parse_strict, parse_strict_limited,
};
pub use v2::*;
pub use wire::{
    MAX_SAFE_INTEGER, WireFormError, WireInt, WireUint, bounded_unsigned_schema, exact_signed,
    exact_unsigned, positive_unsigned_schema,
};

pub use adapter::{
    AdapterDtoError, AdapterLimitsDto, AdapterOperationDto, AdapterRequestDto, AdapterResponseDto,
    AdapterStatusDto, FactValueDto, InventoryDto, InventoryEntryDto,
};
pub use artifact_transformation::{
    ARTIFACT_TRANSFORMATION_DSSE_PAYLOAD_TYPE, ArtifactTransformationInput,
    ArtifactTransformationV2Dto, ArtifactTransformationV2Error, CheckedArtifactTransformationV2,
};
pub use attestation::{
    AttestationDtoError, AttestationPredicateDto, AttestationSubjectDto, DSSE_PAYLOAD_TYPE,
    DsseEnvelopeDto, DsseSignatureDto, IN_TOTO_STATEMENT_V1, InTotoStatementDto, SubjectDigestDto,
};
pub use attestation_v2::{
    AttestationFacetOutcomeV2Dto, AttestationPredicateV2Dto, AttestationTargetConformanceV2,
    AttestationTargetOutcomeV2Dto, AttestationUnresolvedV2Dto, AttestationV2DtoError,
    InTotoStatementV2Dto,
};
pub use evidence::{
    AttachmentDto, AttemptDto, CountsDto, EvidenceDtoError, EvidencePayloadDto, EvidenceResultDto,
    EvidenceSelectorDto, EvidenceSubjectDto, ExecutionPayloadDto, ScopeSubjectDto, TestResultDto,
};
pub use query_v2::*;
pub use records::{
    MAX_RELEASE_RECORD_BYTES, ReleaseRecordDto, RuntimeFactDto, RuntimeFactsDto,
    RuntimeFactsDtoError,
};
pub use release_authorization::{
    CheckedReleaseAuthorizationRecordV2, CheckedReleaseAuthorizationRequestV2,
    ReleaseAuthorizationRecordKindV2, ReleaseAuthorizationRecordV2Dto,
    ReleaseAuthorizationRequestKindV2, ReleaseAuthorizationRequestV2Dto,
    ReleaseAuthorizationTermsV2Dto, ReleaseAuthorizationV2Dto, ReleaseAuthorizationV2Error,
    ReleaseDeviationV2Dto, ReleasePromotionArtifactV2Dto,
};
pub use release_evaluation_context::{
    CheckedReleaseEvaluationContextV2, CheckedReleaseEvaluationPhaseV2,
    ReleaseEvaluationContextError, ReleaseEvaluationContextV2Dto, ReleaseEvaluationPhaseV2Dto,
};
pub use release_promotion_receipt::{
    CheckedReleasePromotionReceiptV2, ReleasePromotionReceiptInput, ReleasePromotionReceiptV2Dto,
    ReleasePromotionReceiptV2Error,
};
pub use report::{
    CommandIdentity, CommandResultDto, DiagnosticDto, EvaluationModeDto, InvocationContextDto,
    MAX_REPORT_JSON_BYTES, ProfileValueDto, ReportBuildError, ReportEnvelope, ResultSchema,
    SeverityDto, SourceLocationDto, SourcePositionDto, ToolVersionDto,
};
pub use results::*;
mod failure_v2;
pub use failure_v2::*;
mod command_result_v2;
pub use command_result_v2::{
    ContextProjectionSection, command_result_schema_v2, project_context_capture_v2,
    project_obligation_v2,
};
mod verification_v2;
pub use sarif::{
    SARIF_SCHEMA, SarifArtifactLocationDto, SarifDriverDto, SarifLocationDto, SarifLogDto,
    SarifMessageDto, SarifPhysicalLocationDto, SarifRegionDto, SarifResultDto, SarifRuleDto,
    SarifRunDto, SarifToolDto,
};
pub use schema::{
    ADAPTER_REQUEST_SCHEMA, ADAPTER_REQUEST_SCHEMA_V2, ADAPTER_RESPONSE_SCHEMA,
    ADAPTER_RESPONSE_SCHEMA_V2, ARTIFACT_TRANSFORMATION_SCHEMA_V2, ATTESTATION_SCHEMA,
    ATTESTATION_SCHEMA_V2, COMMAND_FAILURE_SCHEMA_V2, COMMAND_RESULT_SCHEMA_V2,
    COMPARISON_CONTEXT_SCHEMA_V2, DIAGNOSTIC_SCHEMA, EVIDENCE_RESULT_SCHEMA,
    EVIDENCE_RESULT_SCHEMA_V2, INVENTORY_SCHEMA, INVENTORY_SCHEMA_V2, PROTOCOL_SCHEMAS,
    RELEASE_AUTHORIZATION_SCHEMA_V2, RELEASE_EVALUATION_CONTEXT_SCHEMA_V2,
    RELEASE_PROMOTION_RECEIPT_SCHEMA_V2, RELEASE_RECORD_SCHEMA, RESULT_SCHEMA, RESULT_SCHEMA_V2,
    RUNTIME_FACTS_SCHEMA, RUNTIME_FACTS_SCHEMA_V2, SEMANTIC_GRAPH_SCHEMA_V2,
    SUBJECT_MANIFEST_SCHEMA_V2, TEST_RESULT_SCHEMA, V2_PROTOCOL_SCHEMAS,
    VERIFICATION_RESULT_SCHEMA_V2, protocol_schemas,
};
pub use verification_v2::*;
