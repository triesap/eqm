//! Pull-only publication of immutable decision identities.

use super::PreparedDecisionQuery;
use eqm_domain::Sha256Digest;
use eqm_protocol::{DecisionChangeSignalV2, DecisionGenerationV2};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// An application change feed could not issue a fresh generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecisionChangeError {
    /// System entropy was unavailable when opening the feed.
    Entropy,
    /// The feed cannot advance without reusing a sequence.
    SequenceExhausted,
}

impl Display for DecisionChangeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Entropy => "decision change feed could not obtain its identity",
            Self::SequenceExhausted => "decision change feed sequence is exhausted",
        })
    }
}

impl Error for DecisionChangeError {}

/// One owner-scoped feed with constant retained state.
///
/// Only the current publication and its predecessor are retained. Consumers
/// hold their own generation and poll synchronously, so dropping a poll
/// creates no subscription, task, or queued work. Callers authorize and read
/// the indicated snapshot through their existing application entry points.
pub struct DecisionChangeFeed {
    feed: Sha256Digest,
    current: DecisionGenerationV2,
    previous: Option<DecisionGenerationV2>,
}

impl DecisionChangeFeed {
    /// Opens a fresh feed for one authorized, already prepared decision.
    pub fn new(initial: &PreparedDecisionQuery) -> Result<Self, DecisionChangeError> {
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|_| DecisionChangeError::Entropy)?;
        Ok(Self::start(
            Sha256Digest::hash_content(&nonce),
            initial.snapshot,
        ))
    }

    fn start(feed: Sha256Digest, initial: Sha256Digest) -> Self {
        Self {
            feed,
            current: DecisionGenerationV2::new(feed, 0, initial),
            previous: None,
        }
    }

    /// Publishes an already prepared decision after its availability is established.
    /// Repeated publication of the current snapshot leaves its generation intact.
    pub fn publish(&mut self, decision: &PreparedDecisionQuery) -> Result<(), DecisionChangeError> {
        self.advance(decision.snapshot)
    }

    fn advance(&mut self, snapshot: Sha256Digest) -> Result<(), DecisionChangeError> {
        if snapshot == self.current.snapshot() {
            return Ok(());
        }
        let sequence = self
            .current
            .sequence()
            .checked_add(1)
            .ok_or(DecisionChangeError::SequenceExhausted)?;
        let next = DecisionGenerationV2::new(self.feed, sequence, snapshot);
        self.previous = Some(std::mem::replace(&mut self.current, next));
        Ok(())
    }

    /// Observes the latest identity and at most one contiguous transition.
    /// A missing, foreign, or skipped generation requires an explicit resync.
    #[must_use]
    pub fn poll(&self, known: Option<DecisionGenerationV2>) -> DecisionChangeSignalV2 {
        let current = self.current;
        if known == Some(current) {
            return DecisionChangeSignalV2::Unchanged { current };
        }
        if let Some(previous) = self.previous.filter(|previous| known == Some(*previous)) {
            return DecisionChangeSignalV2::Changed { previous, current };
        }
        DecisionChangeSignalV2::ResyncRequired { current }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhaustion_preserves_the_last_publication() {
        let scope = Sha256Digest::hash_content(b"feed fixture");
        let initial = Sha256Digest::hash_content(b"known snapshot");
        let mut feed = DecisionChangeFeed::start(scope, initial);
        feed.current = DecisionGenerationV2::new(scope, u64::MAX, initial);
        let last = feed.current;
        assert_eq!(feed.advance(initial), Ok(()));
        assert_eq!(
            feed.advance(Sha256Digest::hash_content(b"new snapshot")),
            Err(DecisionChangeError::SequenceExhausted)
        );
        assert_eq!(
            feed.poll(Some(last)),
            DecisionChangeSignalV2::Unchanged { current: last }
        );
    }
}
