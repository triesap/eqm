//! In-memory controls for the storage capability boundary.

use eqm_application::{
    EvidenceReadRequest, admit_evidence_bytes,
    storage::{
        EvidenceIndexReader, EvidenceReadSnapshot, ImmutableObjectReader, IndexedEvidenceReference,
        StorageError, StoredAttemptRequest, read_stored_attempt,
    },
};
use eqm_domain::{
    EvidenceKind, EvidenceLineage, EvidenceSubject, RawEvidenceObject, RawObjectDigest,
    SemanticEvidenceDigest,
};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::num::NonZeroUsize;

#[derive(Clone)]
struct Snapshot {
    generation: u64,
    subject: EvidenceSubject,
    lineage: EvidenceLineage,
    references: BTreeSet<IndexedEvidenceReference>,
}

impl EvidenceReadSnapshot for Snapshot {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn attempt_references(
        &self,
        request: &StoredAttemptRequest<'_>,
    ) -> Result<BTreeSet<IndexedEvidenceReference>, StorageError> {
        if request.subject == &self.subject && request.lineage == &self.lineage {
            Ok(self.references.clone())
        } else {
            Ok(BTreeSet::new())
        }
    }
}

struct Index(Snapshot);

impl EvidenceIndexReader for Index {
    type Snapshot<'a> = Snapshot;

    fn read_snapshot(&mut self) -> Result<Self::Snapshot<'_>, StorageError> {
        Ok(self.0.clone())
    }
}

#[derive(Default)]
struct Objects(BTreeMap<RawObjectDigest, RawEvidenceObject>);

impl ImmutableObjectReader for Objects {
    fn read_object(
        &self,
        digest: RawObjectDigest,
        _limit: NonZeroUsize,
    ) -> Result<RawEvidenceObject, StorageError> {
        // The capability boundary also rejects provider output that ignores its bound.
        self.0
            .get(&digest)
            .cloned()
            .ok_or(StorageError::MissingObject(digest))
    }
}

#[test]
fn stored_attempt_requires_complete_originals_and_rejects_conflicting_claims()
-> Result<(), Box<dyn Error>> {
    let kind = EvidenceKind::Test;
    let directory = super::kind_fixture(kind)?;
    let session = super::session_for(directory.path())?;
    let (value, expected) = super::record_for_kind(&super::projections(&session)?, kind)?;
    let compact = super::seal(value)?;
    let pretty = serde_json::to_vec_pretty(compact.record())?;
    let lineage = super::lineage()?;
    let execution = super::execution()?;
    let admitted = admit_evidence_bytes(compact.raw_bytes(), &lineage, &execution, &expected)?;
    let other = admit_evidence_bytes(&pretty, &lineage, &execution, &expected)?;
    let claimed = admitted.semantic_identity();
    assert_eq!(other.semantic_identity(), claimed);
    assert_ne!(admitted.raw_identity(), other.raw_identity());
    let raw = RawEvidenceObject::new(admitted.raw_bytes())?;
    let alternate = RawEvidenceObject::new(other.raw_bytes())?;
    let byte_budget = raw.bytes().len() + alternate.bytes().len();
    let subject = admitted.result().subject();
    let first = IndexedEvidenceReference {
        raw: admitted.raw_identity(),
        semantic: claimed,
    };
    let second = IndexedEvidenceReference {
        raw: other.raw_identity(),
        semantic: claimed,
    };
    let mut index = Index(Snapshot {
        generation: 17,
        subject: subject.clone(),
        lineage: lineage.clone(),
        references: BTreeSet::from([first, second]),
    });
    let snapshot = index.read_snapshot()?;
    let request = StoredAttemptRequest {
        subject,
        lineage: &lineage,
        references: EvidenceReadRequest::new(2)?,
        bytes: NonZeroUsize::new(byte_budget).ok_or("byte budget")?,
    };

    let mut objects = Objects(BTreeMap::from([(first.raw, raw.clone())]));
    assert_eq!(
        read_stored_attempt(&snapshot, &objects, &request),
        Err(StorageError::MissingObject(second.raw))
    );
    objects.0.insert(second.raw, raw);
    assert_eq!(
        read_stored_attempt(&snapshot, &objects, &request),
        Err(StorageError::CorruptObject(second.raw))
    );
    objects.0.insert(second.raw, alternate);
    let available = read_stored_attempt(&snapshot, &objects, &request)?;
    assert_eq!(available.generation(), 17);
    assert_eq!(available.indexed_semantic(), claimed);
    let expected_bytes = BTreeMap::from([
        (first.raw, admitted.raw_bytes()),
        (second.raw, other.raw_bytes()),
    ]);
    let actual_bytes = available
        .originals()
        .iter()
        .map(|original| (original.digest(), original.bytes()))
        .collect::<Vec<_>>();
    assert_eq!(actual_bytes, expected_bytes.into_iter().collect::<Vec<_>>());

    for smaller in [
        StoredAttemptRequest {
            references: EvidenceReadRequest::new(1)?,
            ..request
        },
        StoredAttemptRequest {
            bytes: NonZeroUsize::new(byte_budget - 1).ok_or("byte budget")?,
            ..request
        },
    ] {
        assert_eq!(
            read_stored_attempt(&snapshot, &objects, &smaller),
            Err(StorageError::LimitExceeded)
        );
    }
    index.0.references.insert(IndexedEvidenceReference {
        semantic: SemanticEvidenceDigest::hash_content(b"contradictory claim"),
        ..second
    });
    index.0.references.remove(&second);
    index.0.generation += 1;
    let advanced = index.read_snapshot()?;
    assert_eq!(advanced.generation(), 18);
    assert_eq!(
        read_stored_attempt(&advanced, &Objects::default(), &request),
        Err(StorageError::AttemptConflict)
    );
    assert_eq!(
        read_stored_attempt(&snapshot, &objects, &request)?,
        available
    );
    Ok(())
}
