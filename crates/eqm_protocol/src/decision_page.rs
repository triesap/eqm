//! Bounded pagination of immutable decision obligations.

use crate::{
    CanonicalSet, DecisionExplanation, DecisionFacetStateV2, DecisionQueryContextV2,
    MAX_OBLIGATION_QUERY_RECORDS, MAX_REPORT_JSON_BYTES, StrictJsonError, WireUint,
    canonical_member_bytes, strict_from_slice_limited,
};
use eqm_domain::{Sha256Digest, TargetId, UnitId};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Minimum budget that can carry the complete compact page error envelope.
pub const MIN_DECISION_PAGE_BYTES: usize = 512;
/// Maximum encoded cursor size admitted before JSON decoding.
pub const MAX_DECISION_CURSOR_BYTES: usize = 512;

/// Saved obligation rows selected by the decision view.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionPageViewV2 {
    /// Every obligation.
    Obligations,
    /// Obligations with a finding.
    Findings,
    /// Inventory, exposure, and structural checks.
    InventoryAndExposure,
    /// Applied, rejected, or competing waiver claims.
    Waivers,
}

/// Presentation membership filters with canonical, unordered facet states.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionPageFilterV2 {
    /// The decision view supplying obligation rows.
    pub view: DecisionPageViewV2,
    /// Exact unit, or every unit when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Exact target, retaining unknown participation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Included evaluation states. Empty selects every state.
    pub states: CanonicalSet<DecisionFacetStateV2>,
}

impl DecisionPageFilterV2 {
    /// The canonical identity of this validated display filter.
    pub fn identity(&self) -> Option<Sha256Digest> {
        if self
            .unit
            .as_ref()
            .is_some_and(|value| value.parse::<UnitId>().is_err())
            || self
                .target
                .as_ref()
                .is_some_and(|value| value.parse::<TargetId>().is_err())
        {
            return None;
        }
        canonical_member_bytes(&("eqm:decision-query-filter:v1", self))
            .ok()
            .map(|bytes| Sha256Digest::hash_content(&bytes))
    }

    /// Selects a saved obligation for display without changing the decision.
    #[must_use]
    pub fn matches(&self, obligation: &DecisionExplanation) -> bool {
        self.unit
            .as_deref()
            .is_none_or(|unit| unit == obligation.coordinate.unit)
            && self
                .target
                .as_deref()
                .is_none_or(|target| obligation.coordinate.subject.displays_target(target))
            && (self.states.is_empty() || self.states.contains(&obligation.state))
    }
}

/// Stable obligation ordering identified by continuation cursors.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionPageOrderV2 {
    /// Ascending semantic obligation identity.
    ObligationAscending,
    /// Descending semantic obligation identity.
    ObligationDescending,
}

/// Exact snapshot, display filter, order and exclusive continuation anchor.
/// A cursor supplies only position and conveys no authority.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionPageCursorV2 {
    snapshot: String,
    filter: String,
    order: DecisionPageOrderV2,
    after: String,
}

impl DecisionPageCursorV2 {
    /// Constructs the continuation for an exact obligation already shown.
    #[must_use]
    pub fn new(
        snapshot: Sha256Digest,
        filter: Sha256Digest,
        order: DecisionPageOrderV2,
        after: Sha256Digest,
    ) -> Self {
        Self {
            snapshot: snapshot.to_string(),
            filter: filter.to_string(),
            order,
            after: after.to_string(),
        }
    }

    /// Parses a size-limited cursor and rejects duplicate or unknown members.
    pub fn from_json(bytes: &[u8]) -> Result<Self, StrictJsonError> {
        let cursor: Self = strict_from_slice_limited(bytes, MAX_DECISION_CURSOR_BYTES)?;
        if cursor.snapshot.parse::<Sha256Digest>().is_err()
            || cursor.filter.parse::<Sha256Digest>().is_err()
            || cursor.after.parse::<Sha256Digest>().is_err()
        {
            return Err(StrictJsonError::Conversion);
        }
        Ok(cursor)
    }

    /// Returns a valid anchor only for the exact requested presentation context.
    #[must_use]
    pub fn anchor(
        &self,
        snapshot: &str,
        filter: Sha256Digest,
        order: DecisionPageOrderV2,
    ) -> Option<Sha256Digest> {
        if self.snapshot != snapshot
            || self.filter.parse().ok() != Some(filter)
            || self.order != order
        {
            return None;
        }
        self.after.parse().ok()
    }
}

/// Validated ceilings for a complete encoded page and its record count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecisionPageLimits {
    records: usize,
    bytes: usize,
}

/// Limits cannot represent an admitted complete response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecisionPageLimitError;

impl Display for DecisionPageLimitError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("decision page limits are outside the admitted range")
    }
}

impl Error for DecisionPageLimitError {}

impl DecisionPageLimits {
    /// A byte budget below the minimum complete error is rejected at setup.
    pub const fn new(records: usize, bytes: usize) -> Result<Self, DecisionPageLimitError> {
        if records == 0
            || records > MAX_OBLIGATION_QUERY_RECORDS
            || bytes < MIN_DECISION_PAGE_BYTES
            || bytes > MAX_REPORT_JSON_BYTES
        {
            return Err(DecisionPageLimitError);
        }
        Ok(Self { records, bytes })
    }

    /// Maximum number of complete obligation records in a page.
    #[must_use]
    pub const fn records(self) -> usize {
        self.records
    }

    /// Maximum bytes in the entire serialized page envelope.
    #[must_use]
    pub const fn bytes(self) -> usize {
        self.bytes
    }
}

/// Stable compact error codes carried inside the bounded page envelope.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionPageErrorCodeV2 {
    /// Invalid unit or target filter.
    InvalidFilter,
    /// Ill-formed or oversized cursor encoding.
    InvalidCursor,
    /// Continuation context differs in snapshot, filter, or order.
    CursorContextMismatch,
    /// The anchor is absent from the selected records or has no following page.
    CursorPositionUnavailable,
    /// The complete metadata or next record cannot fit in the declared bytes.
    PageDoesNotFit,
}

/// Complete page payload. Its context always retains the full snapshot totals.
#[derive(Debug, Serialize)]
pub struct DecisionPageV2<'a> {
    /// Exact filter used for display.
    pub filter: &'a DecisionPageFilterV2,
    /// Exact ordering used for display.
    pub order: DecisionPageOrderV2,
    /// Total obligations matching the filter before page selection.
    pub matching: WireUint,
    /// Matching obligations before this page.
    pub omitted_before: WireUint,
    /// Matching obligations after this page.
    pub omitted_after: WireUint,
    /// Whether the filter omits obligations from the full presentation.
    pub presentation_filtered: bool,
    /// Whether pagination omits any matching obligations.
    pub truncated: bool,
    /// Whole saved obligation explanations.
    pub records: &'a [&'a DecisionExplanation],
    /// Exclusive continuation, present only when more matching records exist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<DecisionPageCursorV2>,
}

/// Complete success or error envelope measured under one page budget.
#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DecisionPageReplyV2<'a> {
    /// One complete page and the full immutable decision context.
    Page {
        /// Snapshot identity and original denominator.
        context: &'a DecisionQueryContextV2,
        /// Requested page.
        result: DecisionPageV2<'a>,
    },
    /// A bounded explicit failure with no partial records.
    Error {
        /// Snapshot identity and original denominator.
        context: &'a DecisionQueryContextV2,
        /// Reason the requested page could not be returned.
        code: DecisionPageErrorCodeV2,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_cursor_members_and_insufficient_budget() -> Result<(), Box<dyn Error>> {
        let digest = Sha256Digest::hash_content(b"cursor fixture");
        let order = DecisionPageOrderV2::ObligationAscending;
        let cursor = DecisionPageCursorV2::new(digest, digest, order, digest);
        let json = serde_json::to_string(&cursor)?;
        assert_eq!(DecisionPageCursorV2::from_json(json.as_bytes()), Ok(cursor));
        let members = json.strip_suffix('}').ok_or("cursor object")?;
        for invalid in [
            json.replace(&digest.to_string(), "invalid"),
            format!("{members},\"after\":\"{digest}\"}}"),
            format!("{members},\"unknown\":0}}"),
        ] {
            assert!(DecisionPageCursorV2::from_json(invalid.as_bytes()).is_err());
        }
        assert_eq!(
            DecisionPageLimits::new(1, MIN_DECISION_PAGE_BYTES - 1),
            Err(DecisionPageLimitError)
        );
        Ok(())
    }
}
