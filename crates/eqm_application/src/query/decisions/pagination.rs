//! Exact presentation pagination over a prepared decision.

use super::{PreparedDecisionQuery, has_inventory_or_exposure, has_waiver};
use eqm_domain::Sha256Digest;
use eqm_protocol::{
    BoundedJsonError, DecisionExplanation, DecisionPageCursorV2, DecisionPageErrorCodeV2,
    DecisionPageFilterV2, DecisionPageLimits, DecisionPageOrderV2, DecisionPageReplyV2,
    DecisionPageV2, DecisionPageViewV2, WireUint, bounded_json_size, to_bounded_json,
};

struct PageWindow<'a> {
    matching: usize,
    before: usize,
    records: Vec<(Sha256Digest, &'a DecisionExplanation)>,
}

impl PreparedDecisionQuery {
    /// Encodes a complete page or a bounded structured refusal.
    ///
    /// The byte limit includes the context, records, truncation metadata, and
    /// cursor. The record limit counts whole obligations. The caller passes
    /// the previous page's cursor object as bounded JSON for a continuation.
    pub fn obligation_page(
        &self,
        filter: &DecisionPageFilterV2,
        order: DecisionPageOrderV2,
        continuation: Option<&[u8]>,
        limits: DecisionPageLimits,
    ) -> Result<Vec<u8>, BoundedJsonError> {
        use DecisionPageErrorCodeV2::*;
        let encode_error = |code| {
            to_bounded_json(
                &DecisionPageReplyV2::Error {
                    context: &self.context,
                    code,
                },
                limits.bytes(),
            )
        };
        let Some(filter_identity) = filter.identity() else {
            return encode_error(InvalidFilter);
        };
        let anchor = if let Some(encoded) = continuation {
            let Ok(cursor) = DecisionPageCursorV2::from_json(encoded) else {
                return encode_error(InvalidCursor);
            };
            let Some(anchor) = cursor.anchor(&self.context.snapshot, filter_identity, order) else {
                return encode_error(CursorContextMismatch);
            };
            Some(anchor)
        } else {
            None
        };
        let rows = self.obligations.iter();
        let window = match order {
            DecisionPageOrderV2::ObligationAscending => {
                window(rows, filter, anchor, limits.records())
            }
            DecisionPageOrderV2::ObligationDescending => {
                window(rows.rev(), filter, anchor, limits.records())
            }
        };
        let Some(window) = window else {
            return encode_error(CursorPositionUnavailable);
        };
        let records: Vec<_> = window.records.iter().map(|(_, record)| *record).collect();
        let page = |size: usize, include_records: bool| {
            let after = window.matching - window.before - size;
            let selected = &window.records[..size];
            let next_cursor = selected.last().filter(|_| after != 0).map(|(last, _)| {
                DecisionPageCursorV2::new(self.snapshot, filter_identity, order, *last)
            });
            DecisionPageReplyV2::Page {
                context: &self.context,
                result: DecisionPageV2 {
                    filter,
                    order,
                    matching: WireUint::new(window.matching as u64),
                    omitted_before: WireUint::new(window.before as u64),
                    omitted_after: WireUint::new(after as u64),
                    presentation_filtered: self.obligations.len() != window.matching,
                    truncated: window.before != 0 || after != 0,
                    records: &records[..if include_records { size } else { 0 }],
                    next_cursor,
                },
            }
        };
        let size = records.len();
        match to_bounded_json(&page(size, true), limits.bytes()) {
            result @ Ok(_) | result @ Err(BoundedJsonError::Serialize(_)) => return result,
            Err(BoundedJsonError::LimitExceeded) => {}
        }
        // Every smaller prefix has a fixed-size cursor. Measure each record
        // once, then search the exact envelope sizes without serializing the
        // same records repeatedly. An empty records array already accounts
        // for its brackets, so only record bytes and commas are added.
        let mut prefixes = Vec::new();
        let mut payload_bytes = 0;
        for record in records.iter().take(size.saturating_sub(1)) {
            let comma = usize::from(!prefixes.is_empty());
            let Some(remaining) = limits.bytes().checked_sub(payload_bytes + comma) else {
                break;
            };
            match bounded_json_size(*record, remaining) {
                Ok(record_bytes) => {
                    payload_bytes += record_bytes + comma;
                    prefixes.push(payload_bytes);
                }
                Err(BoundedJsonError::LimitExceeded) => break,
                Err(error) => return Err(error),
            }
        }
        let mut high = prefixes.len();
        let mut low = 1;
        let mut fitted = None;
        while low <= high {
            let size = low + (high - low) / 2;
            let remaining = limits.bytes() - prefixes[size - 1];
            match bounded_json_size(&page(size, false), remaining) {
                Ok(_) => {
                    fitted = Some(size);
                    low = size + 1;
                }
                Err(BoundedJsonError::LimitExceeded) => high = size - 1,
                Err(error) => return Err(error),
            }
        }
        match fitted {
            Some(size) => to_bounded_json(&page(size, true), limits.bytes()),
            None => encode_error(PageDoesNotFit),
        }
    }
}

fn window<'a>(
    rows: impl Iterator<Item = (&'a Sha256Digest, &'a DecisionExplanation)>,
    filter: &DecisionPageFilterV2,
    anchor: Option<Sha256Digest>,
    limit: usize,
) -> Option<PageWindow<'a>> {
    let mut before = anchor.is_none().then_some(0);
    let mut matching = 0;
    let mut records = Vec::new();
    let selected = |record: &DecisionExplanation| {
        filter.matches(record)
            && match filter.view {
                DecisionPageViewV2::Obligations => true,
                DecisionPageViewV2::Findings => record.state.is_finding(),
                DecisionPageViewV2::InventoryAndExposure => {
                    has_inventory_or_exposure(&record.assessment, record.comparisons.as_ref())
                }
                DecisionPageViewV2::Waivers => has_waiver(record),
            }
    };
    for (identity, record) in rows.filter(|(_, record)| selected(record)) {
        matching += 1;
        if before.is_some() {
            if records.len() < limit {
                records.push((*identity, record));
            }
        } else if Some(*identity) == anchor {
            before = Some(matching);
        }
    }
    let before = before?;
    if anchor.is_some() && before == matching {
        return None;
    }
    Some(PageWindow {
        matching,
        before,
        records,
    })
}
