//! Exact-current schema dispatch and bounded strict DTO decoding.

use crate::dto::v2::{CohortV2Dto, ParticipationV2Dto, ProviderV2Dto, ScenarioV2Dto};
use crate::dto::{
    BindingDto, CapabilityDto, FragmentDto, JourneyDto, PolicyDto, ProfileDto, RunnerDto,
    SurfaceDto, WaiverDto,
};
use crate::{DiscoveredSource, ParsedToml, SourceClass, parse_toml};
use eqm_domain::{
    ExtensionKey, ExtensionNamespace, ExtensionValue, Extensions, RepoPath, SchemaKind, SchemaUri,
    SchemaVersion, Sha256Digest, SourceName,
};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::path::Path;

const MAX_DEPTH: usize = 64;
const MAX_STRING_BYTES: usize = 1024 * 1024;
const MAX_CONTAINER_ENTRIES: usize = 100_000;

/// One strictly decoded authored document.
#[derive(Clone, Debug, PartialEq)]
pub enum DocumentDto {
    /// Capability authority.
    Capability(CapabilityDto),
    /// Journey authority.
    Journey(JourneyDto),
    /// Surface authority.
    Surface(SurfaceDto),
    /// Fragment authority.
    Fragment(FragmentDto),
    /// Binding authority.
    Binding(BindingDto),
    /// Policy authority.
    Policy(PolicyDto),
    /// Profile authority.
    Profile(ProfileDto),
    /// Runner authority.
    Runner(RunnerDto),
    /// Waiver authority.
    Waiver(WaiverDto),
    /// Capability-participation rule authority (v2).
    Participation(ParticipationV2Dto),
    /// Role-bearing scenario occurrence authority (v2).
    Scenario(ScenarioV2Dto),
    /// Declared external provider authority (v2).
    Provider(ProviderV2Dto),
    /// Authored compatibility-cohort authority (v2).
    Cohort(CohortV2Dto),
}

impl DocumentDto {
    fn authority_key(&self) -> Box<str> {
        match self {
            Self::Capability(dto) => format!("capability:{}", dto.id),
            Self::Journey(dto) => format!("journey:{}", dto.id),
            Self::Surface(dto) => format!("surface:{}", dto.id),
            Self::Fragment(dto) => format!("fragment:{}", dto.id),
            Self::Binding(dto) => format!("binding:{}\0{}", dto.target, dto.unit),
            Self::Policy(dto) => format!("policy:{}@{}", dto.id, dto.revision),
            Self::Profile(dto) => format!("profile:{}@{}", dto.id, dto.revision),
            Self::Runner(dto) => format!("runner:{}", dto.id),
            Self::Waiver(dto) => format!("waiver:{}", dto.id),
            Self::Participation(dto) => format!("participation:{}", dto.id),
            Self::Scenario(dto) => format!("scenario:{}@{}", dto.id, dto.revision),
            Self::Provider(dto) => format!("provider:{}", dto.id),
            Self::Cohort(dto) => format!("cohort:{}@{}", dto.id, dto.revision),
        }
        .into_boxed_str()
    }
}

/// A strict DTO paired with its stable repository source identity.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedDocument {
    source: RepoPath,
    document: DocumentDto,
}

impl ValidatedDocument {
    pub(crate) fn new(source: RepoPath, document: DocumentDto) -> Self {
        Self { source, document }
    }

    /// Returns the repository-relative source path.
    #[must_use]
    pub const fn source(&self) -> &RepoPath {
        &self.source
    }

    /// Returns the decoded authored document.
    #[must_use]
    pub const fn document(&self) -> &DocumentDto {
        &self.document
    }
}

/// Decodes discovered sources with aggregate limits and duplicate rejection.
pub fn decode_sources(
    repository_root: &Path,
    sources: &[DiscoveredSource],
) -> Result<Vec<ValidatedDocument>, ValidationError> {
    let mut remaining = crate::confined::MAX_INGRESS_BATCH_BYTES;
    decode_sources_bounded(repository_root, sources, &mut remaining).map(|documents| {
        documents
            .into_iter()
            .map(|(document, _)| document)
            .collect()
    })
}

pub(crate) fn decode_sources_bounded(
    repository_root: &Path,
    sources: &[DiscoveredSource],
    remaining_bytes: &mut usize,
) -> Result<Vec<(ValidatedDocument, Sha256Digest)>, ValidationError> {
    if sources.len() > crate::confined::MAX_INGRESS_ENTRIES {
        return Err(ValidationError::new(
            ValidationErrorKind::TooManyDocuments,
            None,
        ));
    }
    let Some(first) = sources.first() else {
        return Ok(Vec::new());
    };
    let repository_root = repository_root
        .canonicalize()
        .map_err(|_| ValidationError::at(ValidationErrorKind::Filesystem, first.path()))?;
    let mut authorities = BTreeSet::new();
    let mut documents = Vec::with_capacity(sources.len());
    for source in sources {
        let file = crate::confined::ConfinedFile::open(
            &repository_root,
            Path::new(source.path().as_str()),
        )
        .map_err(|_| ValidationError::at(ValidationErrorKind::Filesystem, source.path()))?;
        if file.byte_len() > *remaining_bytes as u64 {
            return Err(ValidationError::at(
                ValidationErrorKind::TotalBytesExceeded,
                source.path(),
            ));
        }
        let bytes = file
            .read(crate::parse::MAX_DOCUMENT_BYTES, remaining_bytes)
            .map_err(|error| {
                let kind = match error {
                    crate::confined::ConfinedReadError::TooLarge => {
                        ValidationErrorKind::DocumentBytesExceeded
                    }
                    _ => ValidationErrorKind::Filesystem,
                };
                ValidationError::at(kind, source.path())
            })?;
        let source_name = SourceName::new(source.path().as_str()).map_err(|_| {
            ValidationError::at(ValidationErrorKind::InvalidSourceName, source.path())
        })?;
        let parsed = parse_toml(source_name, &bytes)
            .map_err(|_| ValidationError::at(ValidationErrorKind::InvalidToml, source.path()))?;
        validate_table(parsed.root(), 1)
            .map_err(|kind| ValidationError::at(kind, source.path()))?;
        validate_extensions(parsed.root())
            .map_err(|kind| ValidationError::at(kind, source.path()))?;
        let document = dispatch(&parsed, source.class())
            .map_err(|kind| ValidationError::at(kind, source.path()))?;
        if !authorities.insert(document.authority_key()) {
            return Err(ValidationError::at(
                ValidationErrorKind::DuplicateAuthority,
                source.path(),
            ));
        }
        documents.push((
            ValidatedDocument::new(source.path().clone(), document),
            parsed.content_digest(),
        ));
    }
    Ok(documents)
}

fn dispatch(parsed: &ParsedToml, class: SourceClass) -> Result<DocumentDto, ValidationErrorKind> {
    let schema = parsed
        .root()
        .get("schema")
        .and_then(toml::Value::as_str)
        .ok_or(ValidationErrorKind::MissingSchema)?;
    let schema: SchemaUri = schema
        .parse()
        .map_err(|_| ValidationErrorKind::WrongSchema)?;
    // The v1 authored contracts stay on v1 field rules. The additive v2
    // participation manifest kind is decoded by its own reader; any other v2
    // manifest URI is a different, not-yet-allocated version and must fail
    // explicitly rather than decode under v1 field rules.
    let v2 = match (schema.version(), schema.kind()) {
        (SchemaVersion::V1, _) => false,
        (SchemaVersion::V2, SchemaKind::Participation) => true,
        (SchemaVersion::V2, SchemaKind::Scenario) => true,
        (SchemaVersion::V2, SchemaKind::Provider) => true,
        (SchemaVersion::V2, SchemaKind::Cohort) => true,
        _ => return Err(ValidationErrorKind::WrongSchema),
    };
    let kind = schema.kind();
    let allowed = if v2 {
        matches!(
            (class, kind),
            (SourceClass::Contract, SchemaKind::Participation)
                | (SourceClass::Contract, SchemaKind::Scenario)
                | (SourceClass::Contract, SchemaKind::Provider)
                | (SourceClass::Contract, SchemaKind::Cohort)
        )
    } else {
        matches!(
            (class, kind),
            (
                SourceClass::Contract,
                SchemaKind::Capability
                    | SchemaKind::Journey
                    | SchemaKind::Surface
                    | SchemaKind::Fragment
            ) | (SourceClass::Binding, SchemaKind::Binding)
                | (SourceClass::Policy, SchemaKind::Policy)
                | (SourceClass::Profile, SchemaKind::Profile)
                | (SourceClass::Runner, SchemaKind::Runner)
                | (SourceClass::Waiver, SchemaKind::Waiver)
        )
    };
    if !allowed {
        return Err(ValidationErrorKind::WrongSourceClass);
    }
    macro_rules! decode {
        ($type:ty, $variant:ident) => {
            toml::from_str::<$type>(parsed.text())
                .map(DocumentDto::$variant)
                .map_err(|_| ValidationErrorKind::InvalidFields)
        };
    }
    match kind {
        SchemaKind::Capability => decode!(CapabilityDto, Capability),
        SchemaKind::Journey => decode!(JourneyDto, Journey),
        SchemaKind::Surface => decode!(SurfaceDto, Surface),
        SchemaKind::Fragment => decode!(FragmentDto, Fragment),
        SchemaKind::Binding => decode!(BindingDto, Binding),
        SchemaKind::Policy => decode!(PolicyDto, Policy),
        SchemaKind::Profile => decode!(ProfileDto, Profile),
        SchemaKind::Runner => decode!(RunnerDto, Runner),
        SchemaKind::Waiver => decode!(WaiverDto, Waiver),
        SchemaKind::Participation => decode!(ParticipationV2Dto, Participation),
        SchemaKind::Scenario => decode!(ScenarioV2Dto, Scenario),
        SchemaKind::Provider => decode!(ProviderV2Dto, Provider),
        SchemaKind::Cohort => decode!(CohortV2Dto, Cohort),
        _ => Err(ValidationErrorKind::WrongSchema),
    }
}

fn validate_value(value: &toml::Value, depth: usize) -> Result<(), ValidationErrorKind> {
    if depth > MAX_DEPTH {
        return Err(ValidationErrorKind::NestingExceeded);
    }
    match value {
        toml::Value::String(value) if value.len() > MAX_STRING_BYTES => {
            Err(ValidationErrorKind::StringExceeded)
        }
        toml::Value::Array(values) => {
            if values.len() > MAX_CONTAINER_ENTRIES {
                return Err(ValidationErrorKind::ContainerExceeded);
            }
            for value in values {
                validate_value(value, depth + 1)?;
            }
            Ok(())
        }
        toml::Value::Table(values) => validate_table(values, depth),
        _ => Ok(()),
    }
}

pub(crate) fn validate_table(table: &toml::Table, depth: usize) -> Result<(), ValidationErrorKind> {
    if depth > MAX_DEPTH {
        return Err(ValidationErrorKind::NestingExceeded);
    }
    if table.len() > MAX_CONTAINER_ENTRIES {
        return Err(ValidationErrorKind::ContainerExceeded);
    }
    for (key, value) in table {
        if key.len() > MAX_STRING_BYTES {
            return Err(ValidationErrorKind::StringExceeded);
        }
        validate_value(value, depth + 1)?;
    }
    Ok(())
}

fn validate_extensions(table: &toml::Table) -> Result<(), ValidationErrorKind> {
    for (key, value) in table {
        if key == "extensions" {
            let values = value
                .as_table()
                .ok_or(ValidationErrorKind::InvalidExtensions)?;
            let converted = values
                .iter()
                .map(|(namespace, value)| {
                    Ok((
                        ExtensionNamespace::new(namespace.as_str())
                            .map_err(|_| ValidationErrorKind::InvalidExtensions)?,
                        extension_value(value)?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>, ValidationErrorKind>>()?;
            Extensions::new(converted).map_err(|_| ValidationErrorKind::InvalidExtensions)?;
        }
        match value {
            toml::Value::Table(nested) => validate_extensions(nested)?,
            toml::Value::Array(values) => {
                for value in values {
                    if let Some(nested) = value.as_table() {
                        validate_extensions(nested)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn extension_value(value: &toml::Value) -> Result<ExtensionValue, ValidationErrorKind> {
    match value {
        toml::Value::Boolean(value) => Ok(ExtensionValue::Boolean(*value)),
        toml::Value::Integer(value) => Ok(ExtensionValue::Integer(*value)),
        toml::Value::String(value) => ExtensionValue::string(value.as_str())
            .map_err(|_| ValidationErrorKind::InvalidExtensions),
        toml::Value::Array(values) => values
            .iter()
            .map(extension_value)
            .collect::<Result<Vec<_>, _>>()
            .map(ExtensionValue::Array),
        toml::Value::Table(values) => values
            .iter()
            .map(|(key, value)| {
                Ok((
                    ExtensionKey::new(key.as_str())
                        .map_err(|_| ValidationErrorKind::InvalidExtensions)?,
                    extension_value(value)?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()
            .map(ExtensionValue::Object),
        toml::Value::Float(_) | toml::Value::Datetime(_) => {
            Err(ValidationErrorKind::InvalidExtensions)
        }
    }
}

/// Source-associated strict validation failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidationError {
    kind: ValidationErrorKind,
    source: Option<RepoPath>,
}

impl ValidationError {
    fn new(kind: ValidationErrorKind, source: Option<RepoPath>) -> Self {
        Self { kind, source }
    }
    fn at(kind: ValidationErrorKind, source: &RepoPath) -> Self {
        Self::new(kind, Some(source.clone()))
    }
    /// Returns the stable error classification.
    #[must_use]
    pub const fn kind(&self) -> ValidationErrorKind {
        self.kind
    }
    /// Returns the repository source when one document caused the error.
    #[must_use]
    pub const fn source(&self) -> Option<&RepoPath> {
        self.source.as_ref()
    }
}

impl Display for ValidationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        if let Some(source) = &self.source {
            write!(formatter, "{}: {:?}", source, self.kind)
        } else {
            write!(formatter, "{:?}", self.kind)
        }
    }
}

impl Error for ValidationError {}

/// Stable strict-validation error classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValidationErrorKind {
    /// More than 10,000 documents were supplied.
    TooManyDocuments,
    /// Aggregate authored bytes exceeded the workspace budget.
    TotalBytesExceeded,
    /// Input could not be read or inspected.
    Filesystem,
    /// Repository path could not become a source identity.
    InvalidSourceName,
    /// TOML was malformed or not UTF-8.
    InvalidToml,
    /// One document exceeded its byte limit.
    DocumentBytesExceeded,
    /// TOML nesting exceeded 64 levels.
    NestingExceeded,
    /// A string exceeded 1 MiB.
    StringExceeded,
    /// An array or table exceeded 100,000 entries.
    ContainerExceeded,
    /// The schema field was absent or not a string.
    MissingSchema,
    /// The schema was not an exact current authored schema.
    WrongSchema,
    /// The document schema was not allowed in its configured source class.
    WrongSourceClass,
    /// Strict DTO decoding rejected fields or shapes.
    InvalidFields,
    /// Extension namespace, key, type, or bounds were invalid.
    InvalidExtensions,
    /// A semantic authority appeared more than once.
    DuplicateAuthority,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const CAPABILITY: &str = r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/capability.schema.json"
id = "account.create"
title = "Account creation"
status = "active"
owners = ["owner://team/accounts"]
"#;

    fn source(path: &str) -> Result<DiscoveredSource, Box<dyn Error>> {
        Ok(DiscoveredSource::new(
            SourceClass::Contract,
            RepoPath::new(path)?,
        ))
    }

    #[test]
    fn exact_current_schema_decodes_and_retains_source() -> Result<(), Box<dyn Error>> {
        let repository = tempfile::tempdir()?;
        fs::create_dir(repository.path().join("eqm"))?;
        fs::write(repository.path().join("eqm/capability.toml"), CAPABILITY)?;
        let documents = decode_sources(repository.path(), &[source("eqm/capability.toml")?])?;
        assert_eq!(documents[0].source().as_str(), "eqm/capability.toml");
        assert!(matches!(
            documents[0].document(),
            DocumentDto::Capability(_)
        ));
        Ok(())
    }

    #[test]
    fn confined_authored_reads_accept_a_relative_repository_root() -> Result<(), Box<dyn Error>> {
        let root = Path::new("tests/fixtures/manifest/valid/minimal");
        let documents = decode_sources(root, &[source("eqm/contracts/capability.toml")?])?;
        assert_eq!(documents.len(), 1);
        let manifest = crate::format_manifest_file(
            root,
            &RepoPath::new("eqm.toml")?,
            crate::FormatMode::DryRun,
        )?;
        assert!(manifest.output.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn confined_source_rejects_replaced_parent_and_oversized_document() -> Result<(), Box<dyn Error>>
    {
        let repository = tempfile::tempdir()?;
        let root = repository.path().canonicalize()?;
        fs::create_dir(root.join("eqm"))?;
        fs::write(root.join("eqm/capability.toml"), CAPABILITY)?;
        let sources = [source("eqm/capability.toml")?];
        assert_eq!(decode_sources(&root, &sources)?.len(), 1);
        fs::File::create(root.join("eqm/capability.toml"))?
            .set_len(crate::parse::MAX_DOCUMENT_BYTES as u64 + 1)?;
        assert_eq!(
            decode_sources(&root, &sources)
                .err()
                .map(|error| error.kind()),
            Some(ValidationErrorKind::DocumentBytesExceeded)
        );

        fs::rename(root.join("eqm"), root.join("other"))?;
        fs::write(root.join("other/capability.toml"), CAPABILITY)?;
        std::os::unix::fs::symlink(root.join("other"), root.join("eqm"))?;
        assert_eq!(
            decode_sources(&root, &sources)
                .err()
                .map(|error| error.kind()),
            Some(ValidationErrorKind::Filesystem)
        );
        Ok(())
    }

    #[test]
    fn old_future_foreign_and_cross_class_schemas_fail() -> Result<(), Box<dyn Error>> {
        for (schema, kind) in [
            (
                "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v0/manifest/capability.schema.json",
                ValidationErrorKind::WrongSchema,
            ),
            (
                "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/capability.schema.json",
                ValidationErrorKind::WrongSchema,
            ),
            (
                "https://example.com/v1/capability",
                ValidationErrorKind::WrongSchema,
            ),
            (
                "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/policy.schema.json",
                ValidationErrorKind::WrongSourceClass,
            ),
        ] {
            let repository = tempfile::tempdir()?;
            fs::write(
                repository.path().join("document.toml"),
                CAPABILITY.replace(
                    "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/capability.schema.json",
                    schema,
                ),
            )?;
            let error = decode_sources(repository.path(), &[source("document.toml")?])
                .err()
                .ok_or("schema unexpectedly accepted")?;
            assert_eq!(error.kind(), kind);
            assert_eq!(error.source().map(RepoPath::as_str), Some("document.toml"));
        }
        Ok(())
    }

    #[test]
    fn unknown_fields_extensions_and_duplicates_fail_closed() -> Result<(), Box<dyn Error>> {
        let repository = tempfile::tempdir()?;
        for (name, body) in [
            ("unknown.toml", format!("{CAPABILITY}legacy = true\n")),
            (
                "extension.toml",
                format!("{CAPABILITY}[extensions.Bad.Namespace]\nvalue = 1\n"),
            ),
        ] {
            fs::write(repository.path().join(name), body)?;
        }
        let unknown = decode_sources(repository.path(), &[source("unknown.toml")?])
            .err()
            .ok_or("unknown field accepted")?;
        assert_eq!(unknown.kind(), ValidationErrorKind::InvalidFields);
        let extension = decode_sources(repository.path(), &[source("extension.toml")?])
            .err()
            .ok_or("invalid extension accepted")?;
        assert_eq!(extension.kind(), ValidationErrorKind::InvalidExtensions);

        fs::write(repository.path().join("a.toml"), CAPABILITY)?;
        fs::write(repository.path().join("b.toml"), CAPABILITY)?;
        let duplicate = decode_sources(repository.path(), &[source("a.toml")?, source("b.toml")?])
            .err()
            .ok_or("duplicate authority accepted")?;
        assert_eq!(duplicate.kind(), ValidationErrorKind::DuplicateAuthority);
        Ok(())
    }

    #[test]
    fn oversized_document_fails_with_its_source() -> Result<(), Box<dyn Error>> {
        let repository = tempfile::tempdir()?;
        fs::write(
            repository.path().join("large.toml"),
            vec![b'a'; 4 * 1024 * 1024 + 1],
        )?;
        let error = decode_sources(repository.path(), &[source("large.toml")?])
            .err()
            .ok_or("oversized document accepted")?;
        assert_eq!(error.kind(), ValidationErrorKind::DocumentBytesExceeded);
        assert_eq!(error.source().map(RepoPath::as_str), Some("large.toml"));
        Ok(())
    }
}
