//! Generation identities and bounded change signals for immutable decisions.

use crate::WireUint;
use eqm_domain::Sha256Digest;
use serde::{Serialize, Serializer};

/// One exact snapshot publication within an application change feed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct DecisionGenerationV2 {
    #[serde(serialize_with = "serialize_digest")]
    feed: Sha256Digest,
    sequence: WireUint,
    #[serde(serialize_with = "serialize_digest")]
    snapshot: Sha256Digest,
}

impl DecisionGenerationV2 {
    /// Constructs a generation for the publisher's exact feed and snapshot.
    #[must_use]
    pub const fn new(feed: Sha256Digest, sequence: u64, snapshot: Sha256Digest) -> Self {
        Self {
            feed,
            sequence: WireUint::new(sequence),
            snapshot,
        }
    }

    /// Returns the non-repeating sequence within this feed.
    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence.get()
    }

    /// Returns the exact immutable snapshot identity to read.
    #[must_use]
    pub const fn snapshot(&self) -> Sha256Digest {
        self.snapshot
    }
}

fn serialize_digest<S: Serializer>(
    digest: &Sha256Digest,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(digest)
}

/// One polling result. Every signal points to a complete immutable snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DecisionChangeSignalV2 {
    /// The consumer already holds the latest exact generation.
    Unchanged {
        /// Current generation.
        current: DecisionGenerationV2,
    },
    /// The consumer holds the one retained immediate predecessor.
    Changed {
        /// Exact predecessor supplied by the consumer.
        previous: DecisionGenerationV2,
        /// New generation to read explicitly.
        current: DecisionGenerationV2,
    },
    /// No contiguous transition is available. The consumer must reload.
    ResyncRequired {
        /// Current generation from which to restart.
        current: DecisionGenerationV2,
    },
}
