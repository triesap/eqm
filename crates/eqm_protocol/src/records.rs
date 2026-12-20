//! Runtime-facts and release-record public DTOs.

#![allow(missing_docs)]

use crate::{
    EvidenceSubjectDto, FactValueDto, ProfileValueDto, RELEASE_RECORD_SCHEMA, RUNTIME_FACTS_SCHEMA,
};
use eqm_domain::{
    AppVersion, BuildNumber, DimensionId, ProducerRef, ProviderId, ReleaseChannel,
    RepositoryIdentity, SelectorText, Sha256Digest, SourceCommit, SurfaceId, TargetId, TrustLevel,
    UtcInstant,
};
use eqm_domain::{ReleaseRecord, RuntimeFact, RuntimeFactsSnapshot};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_RUNTIME_FACTS_BYTES: usize = 16 * 1024 * 1024;
const MAX_RUNTIME_FACTS: usize = 100_000;
/// Byte limit for an exact v1 release-record original.
pub const MAX_RELEASE_RECORD_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeFactDto {
    pub surface: String,
    pub dimension: String,
    pub key: String,
    pub value: FactValueDto,
}

impl From<&RuntimeFact> for RuntimeFactDto {
    fn from(value: &RuntimeFact) -> Self {
        Self {
            surface: value.surface().as_str().to_owned(),
            dimension: value.dimension().as_str().to_owned(),
            key: value.key().as_str().to_owned(),
            value: value.value().into(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeFactsDto {
    pub schema: String,
    pub provider: String,
    pub subject: EvidenceSubjectDto,
    pub target: String,
    pub profile_values: Vec<ProfileValueDto>,
    pub observed_at: String,
    pub expires_at: String,
    pub facts: Vec<RuntimeFactDto>,
    pub producer: String,
    pub claimed_trust: String,
    pub facts_digest: String,
}

impl From<&RuntimeFactsSnapshot> for RuntimeFactsDto {
    fn from(value: &RuntimeFactsSnapshot) -> Self {
        let mut profile_values: Vec<_> = value
            .profile_values()
            .values()
            .flat_map(ProfileValueDto::from_selection)
            .collect();
        profile_values.sort_unstable();
        Self {
            schema: RUNTIME_FACTS_SCHEMA.to_string(),
            provider: value.provider().as_str().to_owned(),
            subject: value.subject().into(),
            target: value.target().as_str().to_owned(),
            profile_values,
            observed_at: value.observed_at().to_string(),
            expires_at: value.expires_at().to_string(),
            facts: value.facts().values().map(RuntimeFactDto::from).collect(),
            producer: value.producer().as_str().to_owned(),
            claimed_trust: value.claimed_trust().to_string(),
            facts_digest: value.facts_digest().to_string(),
        }
    }
}

impl RuntimeFactsDto {
    /// Parses one v1 runtime original with an exact profile and digest identity.
    pub fn from_exact_json(bytes: &[u8]) -> Result<Self, RuntimeFactsDtoError> {
        let record = Self::from_json(bytes)?;
        record.validate_profile_context()?;
        Self::require_exact_digest_identity(bytes)?;
        Ok(record)
    }

    /// Requires one typed revision and one value per profile dimension.
    pub fn validate_profile_context(&self) -> Result<(), RuntimeFactsDtoError> {
        if ProfileValueDto::valid_exact_context(&self.profile_values) {
            Ok(())
        } else {
            Err(RuntimeFactsDtoError::InvalidOrdering)
        }
    }

    /// Requires the canonical form covered by the facts digest to reproduce
    /// the original numeric content exactly. JSON numbers that canonicalize
    /// to a different value, such as integers beyond the exact range, have no
    /// unambiguous digest identity. This does not change what `from_json`
    /// parses.
    pub fn require_exact_digest_identity(bytes: &[u8]) -> Result<(), RuntimeFactsDtoError> {
        if bytes.len() > MAX_RUNTIME_FACTS_BYTES {
            return Err(RuntimeFactsDtoError::TooLarge);
        }
        let mut original: Value =
            crate::strict::parse_strict_limited(bytes, MAX_RUNTIME_FACTS_BYTES)
                .map_err(|_| RuntimeFactsDtoError::Json)?;
        original
            .as_object_mut()
            .ok_or(RuntimeFactsDtoError::Json)?
            .remove("facts_digest");
        let canonical =
            serde_json_canonicalizer::to_vec(&original).map_err(|_| RuntimeFactsDtoError::Json)?;
        let reparsed: Value =
            serde_json::from_slice(&canonical).map_err(|_| RuntimeFactsDtoError::Json)?;
        let exact = serde_json::to_vec(&original).map_err(|_| RuntimeFactsDtoError::Json)?;
        if serde_json::to_vec(&reparsed).map_err(|_| RuntimeFactsDtoError::Json)? == exact {
            Ok(())
        } else {
            Err(RuntimeFactsDtoError::AmbiguousDigest)
        }
    }

    /// Parses, bounds, and validates one immutable runtime-facts snapshot.
    pub fn from_json(bytes: &[u8]) -> Result<Self, RuntimeFactsDtoError> {
        if bytes.len() > MAX_RUNTIME_FACTS_BYTES {
            return Err(RuntimeFactsDtoError::TooLarge);
        }
        let value: Self = crate::strict::from_slice_limited(bytes, MAX_RUNTIME_FACTS_BYTES)
            .map_err(|_| RuntimeFactsDtoError::Json)?;
        if value.schema != RUNTIME_FACTS_SCHEMA.to_string() {
            return Err(RuntimeFactsDtoError::InvalidSchema);
        }
        let claimed: Sha256Digest = value
            .facts_digest
            .parse()
            .map_err(|_| RuntimeFactsDtoError::InvalidDigest)?;
        let mut canonical_value: Value =
            crate::strict::parse_strict_limited(bytes, MAX_RUNTIME_FACTS_BYTES)
                .map_err(|_| RuntimeFactsDtoError::Json)?;
        canonical_value
            .as_object_mut()
            .ok_or(RuntimeFactsDtoError::Json)?
            .remove("facts_digest");
        let canonical = serde_json_canonicalizer::to_vec(&canonical_value)
            .map_err(|_| RuntimeFactsDtoError::Json)?;
        if Sha256Digest::hash_content(&canonical) != claimed {
            return Err(RuntimeFactsDtoError::DigestMismatch);
        }
        validate_runtime_facts(&value)?;
        Ok(value)
    }
}

fn validate_runtime_facts(value: &RuntimeFactsDto) -> Result<(), RuntimeFactsDtoError> {
    let _: ProviderId = value
        .provider
        .parse()
        .map_err(|_| RuntimeFactsDtoError::InvalidIdentity)?;
    let _: TargetId = value
        .target
        .parse()
        .map_err(|_| RuntimeFactsDtoError::InvalidIdentity)?;
    let _: ProducerRef = value
        .producer
        .parse()
        .map_err(|_| RuntimeFactsDtoError::InvalidIdentity)?;
    let _: TrustLevel = value
        .claimed_trust
        .parse()
        .map_err(|_| RuntimeFactsDtoError::InvalidIdentity)?;
    let observed: UtcInstant = value
        .observed_at
        .parse()
        .map_err(|_| RuntimeFactsDtoError::InvalidTime)?;
    let expires: UtcInstant = value
        .expires_at
        .parse()
        .map_err(|_| RuntimeFactsDtoError::InvalidTime)?;
    if expires <= observed {
        return Err(RuntimeFactsDtoError::InvalidTime);
    }
    let _: RepositoryIdentity = value
        .subject
        .repository
        .parse()
        .map_err(|_| RuntimeFactsDtoError::InvalidSubject)?;
    let _: Sha256Digest = value
        .subject
        .repository_id_digest
        .parse()
        .map_err(|_| RuntimeFactsDtoError::InvalidSubject)?;
    let _: SourceCommit = value
        .subject
        .source_commit
        .parse()
        .map_err(|_| RuntimeFactsDtoError::InvalidSubject)?;
    let _: Sha256Digest = value
        .subject
        .target_configuration_digest
        .parse()
        .map_err(|_| RuntimeFactsDtoError::InvalidSubject)?;
    if value
        .subject
        .build_id
        .as_deref()
        .is_some_and(|item| SelectorText::new(item).is_err())
        || value
            .subject
            .artifact_digest
            .as_deref()
            .is_some_and(|item| item.parse::<Sha256Digest>().is_err())
        || !matches!(
            &value.subject.scope,
            crate::ScopeSubjectDto::Target { target } if target == &value.target
        )
    {
        return Err(RuntimeFactsDtoError::InvalidSubject);
    }
    if !strictly_sorted(&value.profile_values)
        || value.facts.len() > MAX_RUNTIME_FACTS
        || !value.facts.windows(2).all(|pair| {
            (&pair[0].surface, &pair[0].dimension, &pair[0].key)
                < (&pair[1].surface, &pair[1].dimension, &pair[1].key)
        })
    {
        return Err(RuntimeFactsDtoError::InvalidOrdering);
    }
    for fact in &value.facts {
        SurfaceId::new(fact.surface.as_str()).map_err(|_| RuntimeFactsDtoError::InvalidFact)?;
        DimensionId::new(fact.dimension.as_str()).map_err(|_| RuntimeFactsDtoError::InvalidFact)?;
        SelectorText::new(fact.key.as_str()).map_err(|_| RuntimeFactsDtoError::InvalidFact)?;
        match &fact.value {
            FactValueDto::Symbol(item) | FactValueDto::Text(item) => {
                SelectorText::new(item.as_str()).map_err(|_| RuntimeFactsDtoError::InvalidFact)?;
            }
            FactValueDto::Boolean(_) => {}
            FactValueDto::Integer(_) => {}
        }
    }
    Ok(())
}

fn strictly_sorted<T: Ord>(values: &[T]) -> bool {
    values.windows(2).all(|pair| pair[0] < pair[1])
}

/// Runtime-facts protocol validation failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeFactsDtoError {
    /// Input exceeded the 16 MiB normalized-result bound.
    TooLarge,
    /// Input was not one closed JSON object.
    Json,
    /// Schema identity was not current.
    InvalidSchema,
    /// Digest syntax was invalid.
    InvalidDigest,
    /// Canonical content did not match the claimed digest.
    DigestMismatch,
    /// Provider, target, producer, or trust identity was invalid.
    InvalidIdentity,
    /// Subject identity was invalid or did not bind the target.
    InvalidSubject,
    /// Observation or expiry time was invalid.
    InvalidTime,
    /// Profiles or fact coordinates were not unique canonical order.
    InvalidOrdering,
    /// A fact coordinate or value was invalid.
    InvalidFact,
    /// The canonical form does not reproduce the original numbers exactly.
    AmbiguousDigest,
}

impl std::fmt::Display for RuntimeFactsDtoError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for RuntimeFactsDtoError {}

#[derive(Clone, Debug, Deserialize, JsonSchema, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRecordDto {
    pub schema: String,
    pub target: String,
    pub app_version: String,
    pub build_number: String,
    pub source_commit: String,
    pub artifact_digest: String,
    pub channel: String,
    pub released_at: String,
    pub producer: String,
    pub claimed_trust: String,
    pub record_digest: String,
}

impl ReleaseRecordDto {
    /// Strictly decodes an exact v1 original and checks its canonical record digest.
    /// The result retains a claim and does not establish verification.
    pub fn decode(bytes: &[u8]) -> Result<(Self, ReleaseRecord), Box<dyn std::error::Error>> {
        let dto: Self = crate::strict_from_slice_limited(bytes, MAX_RELEASE_RECORD_BYTES)?;
        if dto.schema != RELEASE_RECORD_SCHEMA.to_string() {
            return Err("release record schema mismatch".into());
        }
        let claimed: Sha256Digest = dto.record_digest.parse()?;
        let mut value = crate::parse_strict_limited(bytes, MAX_RELEASE_RECORD_BYTES)?;
        value
            .as_object_mut()
            .ok_or("release record object")?
            .remove("record_digest");
        if Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&value)?) != claimed {
            return Err("release record digest mismatch".into());
        }
        let record = ReleaseRecord::new(
            TargetId::new(dto.target.as_str())?,
            AppVersion::new(dto.app_version.as_str())?,
            BuildNumber::new(dto.build_number.as_str())?,
            dto.source_commit.parse::<SourceCommit>()?,
            dto.artifact_digest.parse()?,
            dto.channel.parse::<ReleaseChannel>()?,
            dto.released_at.parse()?,
            dto.producer.parse::<ProducerRef>()?,
            dto.claimed_trust.parse::<TrustLevel>()?,
            claimed,
        );
        Ok((dto, record))
    }
}

impl From<&ReleaseRecord> for ReleaseRecordDto {
    fn from(value: &ReleaseRecord) -> Self {
        Self {
            schema: RELEASE_RECORD_SCHEMA.to_string(),
            target: value.target().as_str().to_owned(),
            app_version: value.app_version().as_str().to_owned(),
            build_number: value.build_number().as_str().to_owned(),
            source_commit: value.source_commit().as_str().to_owned(),
            artifact_digest: value.artifact_digest().to_string(),
            channel: value.channel().to_string(),
            released_at: value.released_at().to_string(),
            producer: value.producer().as_str().to_owned(),
            claimed_trust: value.claimed_trust().to_string(),
            record_digest: value.record_digest().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::error::Error;

    fn runtime_facts() -> Result<Vec<u8>, Box<dyn Error>> {
        let mut value = json!({
            "schema":RUNTIME_FACTS_SCHEMA.to_string(),
            "provider":"runtime.fixture",
            "subject":{
                "repository":"https://example.com/repo",
                "repository_id_digest":Sha256Digest::hash_content(b"https://example.com/repo").to_string(),
                "scope":{"kind":"target","target":"web"},
                "source_commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "build_id":"42",
                "artifact_digest":Sha256Digest::hash_content(b"artifact").to_string(),
                "target_configuration_digest":Sha256Digest::hash_content(b"configuration").to_string()
            },
            "target":"web",
            "profile_values":[],
            "observed_at":"2026-08-08T00:00:00Z",
            "expires_at":"2026-08-09T00:00:00Z",
            "facts":[
                {"surface":"account.create.signup.identifier","dimension":"availability","key":"enabled","value":{"type":"boolean","value":true}},
                {"surface":"account.create.signup.identifier","dimension":"availability","key":"version","value":{"type":"integer","value":i64::MAX}}
            ],
            "producer":"producer://runtime/fixture/snapshot-1",
            "claimed_trust":"signed_ci"
        });
        let digest = Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&value)?);
        value["facts_digest"] = Value::String(digest.to_string());
        Ok(serde_json::to_vec(&value)?)
    }

    #[test]
    fn runtime_facts_bound_is_honored_at_every_parse() -> Result<(), Box<dyn Error>> {
        let base = runtime_facts()?;
        assert!(base.len() < 8 * 1024 * 1024);
        // Beyond the default 8 MiB parser limit but inside the declared 16 MiB
        // envelope: the digest parse must honor the family bound, not 8 MiB.
        let mut beyond_default = base.clone();
        beyond_default.resize(9 * 1024 * 1024, b' ');
        assert!(
            RuntimeFactsDto::from_json(&beyond_default).is_ok(),
            "declared 16 MiB record was rejected at the default parser bound"
        );
        // Exactly at the declared bound passes; one byte over fails as a size
        // error before any parse.
        let mut at_bound = base.clone();
        at_bound.resize(MAX_RUNTIME_FACTS_BYTES, b' ');
        assert!(RuntimeFactsDto::from_json(&at_bound).is_ok());
        let mut over = base;
        over.resize(MAX_RUNTIME_FACTS_BYTES + 1, b' ');
        assert_eq!(
            RuntimeFactsDto::from_json(&over),
            Err(RuntimeFactsDtoError::TooLarge)
        );
        Ok(())
    }

    fn facts_record(count: usize) -> Result<Vec<u8>, Box<dyn Error>> {
        let facts: Vec<RuntimeFactDto> = (0..count)
            .map(|index| RuntimeFactDto {
                surface: "account.create.signup.identifier".to_owned(),
                dimension: "availability".to_owned(),
                key: format!("k{index:06}"),
                value: FactValueDto::Boolean(true),
            })
            .collect();
        let mut value = json!({
            "schema": RUNTIME_FACTS_SCHEMA.to_string(),
            "provider": "runtime.fixture",
            "subject": {
                "repository": "https://example.com/repo",
                "repository_id_digest": Sha256Digest::hash_content(b"https://example.com/repo").to_string(),
                "scope": {"kind": "target", "target": "web"},
                "source_commit": "a".repeat(40),
                "build_id": "42",
                "artifact_digest": Sha256Digest::hash_content(b"artifact").to_string(),
                "target_configuration_digest": Sha256Digest::hash_content(b"configuration").to_string()
            },
            "target": "web",
            "profile_values": [],
            "observed_at": "2026-08-08T00:00:00Z",
            "expires_at": "2026-08-09T00:00:00Z",
            "facts": serde_json::to_value(&facts)?,
            "producer": "producer://runtime/fixture/snapshot-1",
            "claimed_trust": "signed_ci"
        });
        let digest = Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&value)?);
        value["facts_digest"] = Value::String(digest.to_string());
        Ok(serde_json::to_vec(&value)?)
    }

    #[test]
    fn runtime_facts_count_ceiling_is_enforced() -> Result<(), Box<dyn Error>> {
        let at_cap = facts_record(MAX_RUNTIME_FACTS)?;
        assert!(RuntimeFactsDto::from_json(&at_cap).is_ok());
        let over = facts_record(MAX_RUNTIME_FACTS + 1)?;
        assert_eq!(
            RuntimeFactsDto::from_json(&over),
            Err(RuntimeFactsDtoError::InvalidOrdering)
        );
        Ok(())
    }

    #[test]
    fn runtime_facts_digest_subject_and_order_are_strict() -> Result<(), Box<dyn Error>> {
        let bytes = runtime_facts()?;
        let parsed = RuntimeFactsDto::from_json(&bytes);
        assert!(parsed.is_ok(), "{parsed:?}");
        // RF01: v1 facts retain their full signed integer acceptance, including
        // values outside the v2 safe JSON interval.
        assert!(
            parsed
                .as_ref()
                .is_ok_and(|value| value.facts.iter().any(|fact| matches!(
                    &fact.value,
                    FactValueDto::Integer(integer) if *integer == i64::MAX
                )))
        );

        let mut tampered: Value = serde_json::from_slice(&bytes)?;
        tampered["target"] = Value::String("ios".to_owned());
        assert_eq!(
            RuntimeFactsDto::from_json(&serde_json::to_vec(&tampered)?),
            Err(RuntimeFactsDtoError::DigestMismatch)
        );

        let mut duplicate: Value = serde_json::from_slice(&bytes)?;
        let fact = duplicate["facts"][0].clone();
        duplicate["facts"].as_array_mut().ok_or("facts")?.push(fact);
        duplicate
            .as_object_mut()
            .ok_or("object")?
            .remove("facts_digest");
        let digest = Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&duplicate)?);
        duplicate["facts_digest"] = Value::String(digest.to_string());
        assert_eq!(
            RuntimeFactsDto::from_json(&serde_json::to_vec(&duplicate)?),
            Err(RuntimeFactsDtoError::InvalidOrdering)
        );
        Ok(())
    }
}
