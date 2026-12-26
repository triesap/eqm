//! Presentation views of already evaluated immutable decisions.

use crate::evaluation::DecisionSnapshot;
use crate::storage::sqlite::ArchivedDecision;
use eqm_domain::{DigestDomain, MAX_RAW_EVIDENCE_BYTES, Sha256Digest};
pub use eqm_protocol::{
    DecisionExplanation, DecisionFindings, DecisionProvenance, DecisionSummary,
};
use eqm_protocol::{
    DecisionFacetStateV2, DecisionInvocationV2, DecisionQueryContextV2, DecisionQueryViewV2,
    WireUint,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};

mod changes;
mod pagination;

pub use changes::{DecisionChangeError, DecisionChangeFeed};

/// A decision could not be projected coherently.
#[derive(Debug)]
pub enum DecisionQueryError {
    /// The requested bytes did not identify a supported complete decision.
    InvalidSnapshot,
    /// A required obligation and its assessment could not be joined exactly.
    MissingAssessment,
    /// A saved field did not conform to its presentation model.
    Encoding(serde_json::Error),
}

impl Display for DecisionQueryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSnapshot => {
                formatter.write_str("decision query requires an exact supported snapshot")
            }
            Self::MissingAssessment => {
                formatter.write_str("decision scope and assessments do not agree")
            }
            Self::Encoding(error) => {
                write!(formatter, "decision presentation field is invalid: {error}")
            }
        }
    }
}

impl Error for DecisionQueryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Encoding(error) => Some(error),
            _ => None,
        }
    }
}

/// One read-only presentation model shared by transports.
/// Construction consumes saved decision bytes and accepts no acquisition or
/// evaluator capability.
pub struct PreparedDecisionQuery {
    snapshot: Sha256Digest,
    context: DecisionQueryContextV2,
    invocation: DecisionInvocationV2,
    scope: Value,
    inputs: Value,
    obligations: BTreeMap<Sha256Digest, DecisionExplanation>,
    unresolved: Vec<Value>,
    counts: BTreeMap<DecisionFacetStateV2, WireUint>,
    participants: Vec<Value>,
    optional_verification: Value,
}

fn input_index(
    items: impl IntoIterator<Item = Value>,
) -> Result<BTreeMap<Sha256Digest, Value>, DecisionQueryError> {
    let mut indexed = BTreeMap::new();
    for item in items {
        let identity = item["obligation"]
            .as_str()
            .and_then(|digest| digest.parse().ok())
            .ok_or(DecisionQueryError::MissingAssessment)?;
        if indexed.insert(identity, item).is_some() {
            return Err(DecisionQueryError::MissingAssessment);
        }
    }
    Ok(indexed)
}

impl PreparedDecisionQuery {
    /// Maps one in-memory evaluated decision with its exact identity.
    pub fn from_snapshot(snapshot: &DecisionSnapshot<'_>) -> Result<Self, DecisionQueryError> {
        Self::prepare(snapshot.digest(), snapshot.bytes())
    }

    /// Maps one already checked archive through the same application view.
    pub fn from_archive(archive: &ArchivedDecision) -> Result<Self, DecisionQueryError> {
        Self::prepare(archive.reference().decision(), archive.decision().bytes())
    }

    fn prepare(snapshot: Sha256Digest, bytes: &[u8]) -> Result<Self, DecisionQueryError> {
        use DecisionQueryError::{Encoding, InvalidSnapshot, MissingAssessment};
        if bytes.len() > MAX_RAW_EVIDENCE_BYTES
            || Sha256Digest::hash_domain(DigestDomain::Decision, bytes) != snapshot
        {
            return Err(InvalidSnapshot);
        }
        let mut record: Value = serde_json::from_slice(bytes).map_err(Encoding)?;
        if record["kind"].as_str() != Some("eqm:v2:decision") {
            return Err(InvalidSnapshot);
        }
        let scope = record["scope"].take();
        let inputs = record["inputs"].take();
        let mut outcome = record["outcome"].take();
        let context = DecisionQueryContextV2 {
            snapshot: snapshot.to_string(),
            evaluated_at: serde_json::from_value(record["evaluated_at"].take())
                .map_err(Encoding)?,
            denominator: serde_json::from_value(scope["denominator"].clone()).map_err(Encoding)?,
        };
        let invocation = serde_json::from_value(record).map_err(Encoding)?;
        let outcome = outcome.as_object_mut().ok_or(InvalidSnapshot)?;
        let Some(Value::Array(facets)) = outcome.remove("facets") else {
            return Err(InvalidSnapshot);
        };
        let mut assessments = input_index(facets)?;
        // Provenance still exposes the complete original input view.
        let mut comparisons = input_index(
            inputs["comparisons"]
                .as_array()
                .ok_or(InvalidSnapshot)?
                .iter()
                .cloned(),
        )?;
        let mut obligations = BTreeMap::new();
        let mut unresolved = Vec::new();
        let mut counts = BTreeMap::<_, u64>::new();
        for record in scope["records"].as_array().ok_or(InvalidSnapshot)? {
            match record["kind"].as_str() {
                Some("unresolved") => unresolved.push(record.clone()),
                Some("required") => {
                    let reference = record["reference"].as_str().ok_or(MissingAssessment)?;
                    let identity = reference
                        .strip_prefix("eqm:v2:obligation:")
                        .and_then(|digest| digest.parse().ok())
                        .ok_or(MissingAssessment)?;
                    let coordinate =
                        serde_json::from_value(record["coordinate"].clone()).map_err(Encoding)?;
                    let assessment = assessments.remove(&identity).ok_or(MissingAssessment)?;
                    let state =
                        serde_json::from_value(assessment["status"].clone()).map_err(Encoding)?;
                    *counts.entry(state).or_default() += 1;
                    obligations.insert(
                        identity,
                        DecisionExplanation {
                            reference: reference.to_owned(),
                            coordinate,
                            state,
                            assessment,
                            comparisons: comparisons.remove(&identity),
                        },
                    );
                }
                _ => return Err(InvalidSnapshot),
            }
        }
        if !assessments.is_empty()
            || !comparisons.is_empty()
            || obligations.len() as u64 != context.denominator.required.get()
            || unresolved.len() as u64 != context.denominator.unresolved.get()
        {
            return Err(MissingAssessment);
        }
        let participants = serde_json::from_value(outcome.remove("targets").unwrap_or(Value::Null))
            .map_err(Encoding)?;
        let optional_verification = outcome
            .remove("optional_verification")
            .ok_or(InvalidSnapshot)?;
        if !optional_verification.is_array() {
            return Err(InvalidSnapshot);
        }
        Ok(Self {
            snapshot,
            context,
            invocation,
            scope,
            inputs,
            obligations,
            unresolved,
            counts: counts
                .into_iter()
                .map(|(state, count)| (state, WireUint::new(count)))
                .collect(),
            participants,
            optional_verification,
        })
    }

    fn view<T>(&self, result: T) -> DecisionQueryViewV2<'_, T> {
        DecisionQueryViewV2 {
            context: &self.context,
            result,
        }
    }

    /// Gives the complete captured scope, including required and unresolved records.
    #[must_use]
    pub fn scope(&self) -> DecisionQueryViewV2<'_, &Value> {
        self.view(&self.scope)
    }

    /// Lists every saved required assessment in obligation identity order.
    #[must_use]
    pub fn obligations(&self) -> DecisionQueryViewV2<'_, Vec<&DecisionExplanation>> {
        self.view(self.obligations.values().collect())
    }

    /// Shows every retained reason for one exact obligation.
    #[must_use]
    pub fn explain(
        &self,
        obligation: Sha256Digest,
    ) -> DecisionQueryViewV2<'_, Option<&DecisionExplanation>> {
        self.view(self.obligations.get(&obligation))
    }

    /// Exposes all blocked, waived and unavailable evaluations.
    #[must_use]
    pub fn findings(&self) -> DecisionQueryViewV2<'_, DecisionFindings<'_>> {
        self.view(DecisionFindings {
            obligations: self
                .obligations
                .values()
                .filter(|value| value.state.is_finding())
                .collect(),
            unresolved: &self.unresolved,
        })
    }

    /// Exposes the exact inputs and saved evidence audits, including rejected deliveries.
    #[must_use]
    pub fn provenance(&self) -> DecisionQueryViewV2<'_, DecisionProvenance<'_>> {
        self.view(DecisionProvenance {
            invocation: &self.invocation,
            inputs: &self.inputs,
            obligations: self.obligations.values().collect(),
        })
    }

    /// Selects inventory, reference exposure and structural checks from saved decisions.
    #[must_use]
    pub fn inventory_and_exposure(&self) -> DecisionQueryViewV2<'_, Vec<&DecisionExplanation>> {
        self.view(
            self.obligations
                .values()
                .filter(|value| {
                    has_inventory_or_exposure(&value.assessment, value.comparisons.as_ref())
                })
                .collect(),
        )
    }

    /// Selects obligations with applied, rejected, or competing waiver claims.
    #[must_use]
    pub fn waivers(&self) -> DecisionQueryViewV2<'_, Vec<&DecisionExplanation>> {
        self.view(
            self.obligations
                .values()
                .filter(|value| has_waiver(value))
                .collect(),
        )
    }

    /// Shows counts and aggregate results for the unchanged full denominator.
    #[must_use]
    pub fn summary(&self) -> DecisionQueryViewV2<'_, DecisionSummary<'_>> {
        self.view(DecisionSummary {
            counts: &self.counts,
            participants: &self.participants,
            optional_verification: &self.optional_verification,
        })
    }
}

fn has_waiver(value: &DecisionExplanation) -> bool {
    let waiver = &value.assessment["waiver"];
    waiver["applied"].is_string()
        || has_members(&waiver["rejected"])
        || has_members(&waiver["ambiguous"])
}

fn has_members(value: &Value) -> bool {
    value.as_array().is_some_and(|items| !items.is_empty())
}

fn has_inventory_or_exposure(assessment: &Value, comparisons: Option<&Value>) -> bool {
    let mut reasons = assessment["reasons"].as_array().into_iter().flatten();
    let verified = assessment["verification"].as_array().into_iter().flatten();
    let unavailable = assessment["unavailable_verification"]
        .as_array()
        .into_iter()
        .flatten();
    comparisons
        .and_then(|row| row["cases"].as_array())
        .is_some_and(|cases| {
            cases.iter().any(|case| {
                matches!(
                    case["comparison"]["kind"].as_str(),
                    Some("inventory" | "runtime")
                )
            })
        })
        || reasons.any(|reason| matches!(reason["kind"].as_str(), Some("exposure" | "structure"),))
        || verified
            .map(|verification| &verification["input"])
            .chain(unavailable)
            .any(|input| {
                matches!(
                    input["object"]["kind"].as_str(),
                    Some("inventory" | "runtime")
                )
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn saved_decision_rejects_non_object_outcomes_without_panicking() -> Result<(), Box<dyn Error>>
    {
        let mut record = json!({
            "kind": "eqm:v2:decision",
            "evaluated_at": "2026-08-08T00:00:00Z",
            "trust_configuration": "fixture trust configuration",
            "evaluator": {
                "program": "producer://fixture/decision/evaluator", "artifact": "fixture artifact",
                "version": "fixture version", "configuration": "fixture configuration"
            },
            "scope": {"denominator": {"required": 0, "unresolved": 0}, "records": []},
            "inputs": {"comparisons": []},
            "outcome": {"facets": [], "targets": [], "optional_verification": []}
        });
        let prepare = |record: &Value| -> Result<PreparedDecisionQuery, DecisionQueryError> {
            let bytes = serde_json::to_vec(record).map_err(DecisionQueryError::Encoding)?;
            let digest = Sha256Digest::hash_domain(DigestDomain::Decision, &bytes);
            PreparedDecisionQuery::prepare(digest, &bytes)
        };
        assert!(prepare(&record).is_ok());
        for malformed in [
            Value::Null,
            json!("invalid outcome"),
            json!([{}]),
            json!({"facets": {}}),
        ] {
            record["outcome"] = malformed;
            assert!(matches!(
                prepare(&record),
                Err(DecisionQueryError::InvalidSnapshot)
            ));
        }
        Ok(())
    }

    #[test]
    fn inventory_and_exposure_view_includes_missing_and_rejected_inputs() {
        let ordinary = json!({"reasons": [{"kind": "freshness", "state": "stale"}]});
        assert!(!has_inventory_or_exposure(&ordinary, None));
        let inventory = json!({
            "cases": [{"comparison": {"kind": "inventory", "present": false}}]
        });
        assert!(has_inventory_or_exposure(&ordinary, Some(&inventory)));
        let runtime = json!({
            "cases": [{"comparison": {"kind": "runtime", "provider": "fixture.runtime"}}]
        });
        assert!(has_inventory_or_exposure(&ordinary, Some(&runtime)));
        let absent = json!({"unavailable_verification": [{"object": {"kind": "inventory"}}]});
        assert!(has_inventory_or_exposure(&absent, None));
        let rejected = json!({"verification": [{"input": {"object": {"kind": "inventory"}}, "status": "rejected"}]});
        assert!(has_inventory_or_exposure(&rejected, None));
        let runtime = json!({"verification": [{"input": {"object": {"kind": "runtime"}}, "status": "rejected"}]});
        assert!(has_inventory_or_exposure(&runtime, None));
        let exposure = json!({"reasons": [{"kind": "exposure", "state": "failed"}]});
        assert!(has_inventory_or_exposure(&exposure, None));
    }
}
