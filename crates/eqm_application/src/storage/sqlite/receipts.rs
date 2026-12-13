//! Verification receipt references. A stored receipt is a retained claim.
//!
//! Nothing here turns stored bytes into verification facts:
//!
//! ```compile_fail
//! fn mint(original: eqm_application::storage::sqlite::VerificationReceiptOriginal)
//!     -> eqm_engine::VerificationFacts {
//!     original.verified()
//! }
//! ```

use super::publication::{check_current_database, record_raw_object, same_store};
use super::{IndexPublicationError, StoreEvidenceIndex, verify_schema};
use crate::storage::{
    InstallError, InstalledEvidenceObject,
    objects::{read_installed_original, read_installed_original_named},
};
use crate::trust::verification_binding_digest;
use eqm_domain::{MAX_RAW_EVIDENCE_BYTES, RawEvidenceObject, RawObjectDigest, Sha256Digest};
use eqm_engine::VerificationBinding;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroUsize;

/// Independently supplied identity of one verification receipt.
#[derive(Clone, Copy)]
pub struct VerificationReceiptExpectation<'a> {
    /// Exact verification context the receipt claims to cover.
    pub binding: &'a VerificationBinding,
    /// Digest of the exact verifier identity that claims to have produced it.
    pub verifier: Sha256Digest,
}

/// One stored receipt original and its supporting material references.
#[derive(Debug)]
pub struct VerificationReceiptOriginal {
    receipt: RawEvidenceObject,
    material: Vec<Sha256Digest>,
}

impl VerificationReceiptOriginal {
    /// Exact stored receipt bytes. No field of these bytes has been checked.
    #[must_use]
    pub fn receipt(&self) -> &RawEvidenceObject {
        &self.receipt
    }

    /// Digests of the recorded supporting material originals, in digest order.
    /// Each is loaded with
    /// [`StoreEvidenceIndex::read_verification_material`].
    #[must_use]
    pub fn material(&self) -> &[Sha256Digest] {
        &self.material
    }
}

/// A verification receipt could not be recorded or loaded.
#[derive(Debug)]
pub enum VerificationReceiptError {
    /// The installed object or its retained store failed validation.
    Object(InstallError),
    /// The index, schema or exact object metadata failed validation.
    Index(IndexPublicationError),
    /// The expected verification context has no exact identity.
    InvalidBinding,
    /// The receipt belongs to a different recorded context.
    WrongContext,
    /// The exact receipt or material reference was not committed.
    MissingReference,
    /// The original exceeds the requested read budget.
    LimitExceeded,
}

impl Display for VerificationReceiptError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Object(error) => write!(f, "receipt original unavailable: {error}"),
            Self::Index(error) => write!(f, "receipt index unavailable: {error}"),
            Self::InvalidBinding => f.write_str("verification context has no exact identity"),
            Self::WrongContext => {
                f.write_str("receipt differs from the expected verification context")
            }
            Self::MissingReference => f.write_str("receipt reference is missing"),
            Self::LimitExceeded => f.write_str("receipt original exceeds the read budget"),
        }
    }
}

impl Error for VerificationReceiptError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Object(error) => Some(error),
            Self::Index(error) => Some(error),
            _ => None,
        }
    }
}

impl From<IndexPublicationError> for VerificationReceiptError {
    fn from(error: IndexPublicationError) -> Self {
        Self::Index(error)
    }
}

impl From<rusqlite::Error> for VerificationReceiptError {
    fn from(error: rusqlite::Error) -> Self {
        IndexPublicationError::from(error).into()
    }
}

struct ReceiptKey {
    binding: Sha256Digest,
    verifier: Sha256Digest,
    receipt: Sha256Digest,
}

impl ReceiptKey {
    fn new(
        expected: &VerificationReceiptExpectation<'_>,
        receipt: RawObjectDigest,
    ) -> Result<Self, VerificationReceiptError> {
        Ok(Self {
            binding: verification_binding_digest(expected.binding)
                .map_err(|_| VerificationReceiptError::InvalidBinding)?,
            verifier: expected.verifier,
            receipt: receipt.as_digest(),
        })
    }
}

/// Whether the exact receipt original is recorded under any other context.
fn recorded_elsewhere(
    connection: &Connection,
    key: &ReceiptKey,
) -> Result<bool, VerificationReceiptError> {
    connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM main.verification_receipts WHERE raw_digest = ?1)",
            [key.receipt.as_bytes().as_slice()],
            |row| row.get(0),
        )
        .map_err(Into::into)
}

/// Length recorded for an exact receipt reference, or `None` when absent.
fn receipt_length(
    connection: &Connection,
    key: &ReceiptKey,
) -> Result<Option<i64>, VerificationReceiptError> {
    let lookup = connection
        .query_row(
            "SELECT object.byte_length FROM main.verification_receipts AS reference
             LEFT JOIN main.raw_objects AS object ON object.digest = reference.raw_digest
             WHERE reference.binding_digest = ?1 AND reference.verifier_digest = ?2
               AND reference.raw_digest = ?3",
            params![
                key.binding.as_bytes().as_slice(),
                key.verifier.as_bytes().as_slice(),
                key.receipt.as_bytes().as_slice()
            ],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?;
    match lookup {
        Some(Some(length)) => Ok(Some(length)),
        Some(None) => Err(IndexPublicationError::IncompleteReference.into()),
        None => Ok(None),
    }
}

fn bounded_length(length: i64, limit: NonZeroUsize) -> Result<usize, VerificationReceiptError> {
    let length = usize::try_from(length)
        .ok()
        .and_then(NonZeroUsize::new)
        .filter(|length| length.get() <= MAX_RAW_EVIDENCE_BYTES)
        .ok_or(IndexPublicationError::MetadataConflict)?;
    if length > limit {
        return Err(VerificationReceiptError::LimitExceeded);
    }
    Ok(length.get())
}

/// Revalidates one retained original: its installed bytes still hash to its
/// recorded identity, and the entry still has its published name.
fn check_original(object: &InstalledEvidenceObject<'_>) -> Result<(), VerificationReceiptError> {
    object
        .read_original()
        .map_err(VerificationReceiptError::Object)?;
    object
        .check_published_name()
        .map_err(IndexPublicationError::Object)
        .map_err(VerificationReceiptError::Index)
}

impl StoreEvidenceIndex<'_> {
    /// Commits one exact receipt original and its supporting material
    /// references. Returns whether any reference was created. An equal
    /// delivery changes nothing.
    ///
    /// The receipt bytes are not interpreted: no serialized claim of a check,
    /// level or verified state is read, compared or returned. Verification
    /// happens again when these bytes are imported.
    pub fn commit_verification_receipt(
        &mut self,
        installed: &InstalledEvidenceObject<'_>,
        expected: &VerificationReceiptExpectation<'_>,
        material: &[&InstalledEvidenceObject<'_>],
    ) -> Result<bool, VerificationReceiptError> {
        let store = self.store;
        if !same_store(store, installed.store())? {
            return Err(IndexPublicationError::ForeignStore.into());
        }
        for item in material {
            if !same_store(store, item.store())? {
                return Err(IndexPublicationError::ForeignStore.into());
            }
            if item.digest() == installed.digest() {
                return Err(IndexPublicationError::ForeignOriginal.into());
            }
        }
        check_original(installed)?;
        for item in material {
            check_original(item)?;
        }
        let key = ReceiptKey::new(expected, installed.digest())?;
        let length = installed.byte_len().get() as i64;
        check_current_database(store, &self.database, &self.index.connection)?;
        let transaction = self
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        verify_schema(&transaction).map_err(IndexPublicationError::Schema)?;
        let mut created = false;
        match receipt_length(&transaction, &key)? {
            Some(existing) if existing == length => {}
            Some(_) => return Err(IndexPublicationError::MetadataConflict.into()),
            None => {
                record_raw_object(&transaction, key.receipt.as_bytes().as_slice(), length)?;
                transaction.execute(
                    "INSERT INTO main.verification_receipts
                     (binding_digest, verifier_digest, raw_digest) VALUES (?1, ?2, ?3)",
                    params![
                        key.binding.as_bytes().as_slice(),
                        key.verifier.as_bytes().as_slice(),
                        key.receipt.as_bytes().as_slice()
                    ],
                )?;
                created = true;
            }
        }
        let mut recorded: Vec<RawObjectDigest> = Vec::new();
        for item in material {
            let material_digest = item.digest();
            if recorded.contains(&material_digest) {
                continue;
            }
            record_raw_object(
                &transaction,
                material_digest.as_digest().as_bytes().as_slice(),
                item.byte_len().get() as i64,
            )?;
            created |= transaction.execute(
                "INSERT INTO main.verification_material
                 (binding_digest, verifier_digest, receipt_digest, material_digest)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
                params![
                    key.binding.as_bytes().as_slice(),
                    key.verifier.as_bytes().as_slice(),
                    key.receipt.as_bytes().as_slice(),
                    material_digest.as_digest().as_bytes().as_slice()
                ],
            )? > 0;
            recorded.push(material_digest);
        }
        check_current_database(store, &self.database, &transaction)?;
        // The originals are read again after the mutation, so a reference is
        // committed only while its exact bytes are still installed.
        check_original(installed)?;
        for item in material {
            check_original(item)?;
        }
        transaction.commit()?;
        Ok(created)
    }

    /// Loads one stored receipt within its byte budget and lists its
    /// supporting material references. The returned bytes are unchecked.
    pub fn read_verification_receipt(
        &mut self,
        raw: RawObjectDigest,
        expected: &VerificationReceiptExpectation<'_>,
        limit: NonZeroUsize,
    ) -> Result<VerificationReceiptOriginal, VerificationReceiptError> {
        let key = ReceiptKey::new(expected, raw)?;
        let store = self.store;
        check_current_database(store, &self.database, &self.index.connection)?;
        let transaction = self
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        verify_schema(&transaction).map_err(IndexPublicationError::Schema)?;
        let Some(length) = receipt_length(&transaction, &key)? else {
            return Err(match recorded_elsewhere(&transaction, &key)? {
                true => VerificationReceiptError::WrongContext,
                false => VerificationReceiptError::MissingReference,
            });
        };
        let length = bounded_length(length, limit)?;
        let material = {
            let mut statement = transaction.prepare(
                "SELECT reference.material_digest FROM main.verification_material AS reference
                 WHERE reference.binding_digest = ?1 AND reference.verifier_digest = ?2
                   AND reference.receipt_digest = ?3
                 ORDER BY reference.material_digest",
            )?;
            let rows = statement.query_map(
                params![
                    key.binding.as_bytes().as_slice(),
                    key.verifier.as_bytes().as_slice(),
                    key.receipt.as_bytes().as_slice()
                ],
                |row| row.get::<_, Vec<u8>>(0),
            )?;
            let mut material = Vec::new();
            for row in rows {
                let bytes = row?;
                let digest: [u8; 32] = bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| IndexPublicationError::MetadataConflict)?;
                material.push(Sha256Digest::from_bytes(digest));
            }
            material
        };
        let receipt = read_installed_original(
            store,
            raw,
            NonZeroUsize::new(length).ok_or(IndexPublicationError::MetadataConflict)?,
        )
        .map_err(VerificationReceiptError::Object)?;
        check_current_database(store, &self.database, &transaction)?;
        transaction.commit()?;
        Ok(VerificationReceiptOriginal { receipt, material })
    }

    /// Loads one supporting material original of a stored receipt by its exact
    /// digest. A
    /// reference whose original is no longer installed is unavailable.
    pub fn read_verification_material(
        &mut self,
        material: Sha256Digest,
        receipt: RawObjectDigest,
        expected: &VerificationReceiptExpectation<'_>,
        limit: NonZeroUsize,
    ) -> Result<RawEvidenceObject, VerificationReceiptError> {
        let key = ReceiptKey::new(expected, receipt)?;
        let store = self.store;
        check_current_database(store, &self.database, &self.index.connection)?;
        let transaction = self
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        verify_schema(&transaction).map_err(IndexPublicationError::Schema)?;
        let length: Option<Option<i64>> = transaction
            .query_row(
                "SELECT object.byte_length FROM main.verification_material AS reference
                 JOIN main.verification_receipts AS receipt_row
                   ON receipt_row.binding_digest = reference.binding_digest
                  AND receipt_row.verifier_digest = reference.verifier_digest
                  AND receipt_row.raw_digest = reference.receipt_digest
                 LEFT JOIN main.raw_objects AS object ON object.digest = reference.material_digest
                 WHERE reference.binding_digest = ?1 AND reference.verifier_digest = ?2
                   AND reference.receipt_digest = ?3 AND reference.material_digest = ?4",
                params![
                    key.binding.as_bytes().as_slice(),
                    key.verifier.as_bytes().as_slice(),
                    key.receipt.as_bytes().as_slice(),
                    material.as_bytes().as_slice()
                ],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?;
        let length = match length {
            Some(Some(length)) => length,
            Some(None) => return Err(IndexPublicationError::IncompleteReference.into()),
            None => return Err(VerificationReceiptError::MissingReference),
        };
        let length = bounded_length(length, limit)?;
        let original = read_installed_original_named(
            store,
            material,
            NonZeroUsize::new(length).ok_or(IndexPublicationError::MetadataConflict)?,
        )
        .map_err(VerificationReceiptError::Object)?;
        check_current_database(store, &self.database, &transaction)?;
        transaction.commit()?;
        Ok(original)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{
        StoreLocation, StoreRoots, initialize_store_roots, install_staged_evidence_object,
        stage_evidence_object,
    };
    use eqm_domain::{
        EvidenceScopeSubject, EvidenceSubject, ObligationDigest, SemanticEvidenceDigest,
        SourceCommit, TargetConfigurationDigest, TargetId, TrustConfigurationDigest, UtcInstant,
    };
    use eqm_engine::VerificationObject;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    const LIMIT: NonZeroUsize = NonZeroUsize::new(MAX_RAW_EVIDENCE_BYTES).expect("nonzero bound");

    /// A receipt whose bytes claim a verified state, the highest level and one
    /// passed check.
    const FORGED: &[u8] =
        br#"{"verified":true,"effective_trust":"signed_ci","checks":{"signature":"passed"}}"#;

    fn install<'a>(
        store: &'a StoreRoots,
        bytes: &[u8],
    ) -> Result<InstalledEvidenceObject<'a>, Box<dyn Error>> {
        let mut file = tempfile::tempfile()?;
        file.write_all(bytes)?;
        let limit = NonZeroUsize::new(bytes.len()).ok_or("empty fixture")?;
        let staged = stage_evidence_object(store, &file, limit)?;
        Ok(install_staged_evidence_object(&staged)?)
    }

    fn binding(commit: char, trust: &[u8]) -> Result<VerificationBinding, Box<dyn Error>> {
        Ok(VerificationBinding {
            object: VerificationObject::Evidence(SemanticEvidenceDigest::hash_content(
                b"assertion",
            )),
            obligation: ObligationDigest::hash_content(b"obligation"),
            subject: EvidenceSubject::new(
                "https://example.com/fixture".parse()?,
                Sha256Digest::hash_content(b"fixture"),
                EvidenceScopeSubject::Target(TargetId::new("web")?),
                commit.to_string().repeat(40).parse::<SourceCommit>()?,
                None,
                None,
                TargetConfigurationDigest::hash_content(b"configuration").as_digest(),
            ),
            grouped_subjects: None,
            trust_configuration: TrustConfigurationDigest::hash_content(trust),
            evaluated_at: "2026-01-01T00:00:00Z".parse::<UtcInstant>()?,
        })
    }

    #[test]
    fn stored_receipts_stay_unchecked_claims_bound_to_one_context() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let context = binding('a', b"trust")?;
        let verifier = Sha256Digest::hash_content(b"verifier one");
        let expected = VerificationReceiptExpectation {
            binding: &context,
            verifier,
        };
        let other_trust = binding('a', b"later trust policy")?;
        let other_verifier = VerificationReceiptExpectation {
            binding: &context,
            verifier: Sha256Digest::hash_content(b"verifier two"),
        };
        let forged = install(&store, FORGED)?;
        assert!(matches!(
            writer.read_verification_receipt(forged.digest(), &expected, LIMIT),
            Err(VerificationReceiptError::MissingReference)
        ));
        assert!(writer.commit_verification_receipt(&forged, &expected, &[])?);
        assert!(!writer.commit_verification_receipt(&forged, &expected, &[])?);
        let stored = writer.read_verification_receipt(forged.digest(), &expected, LIMIT)?;
        assert_eq!(stored.receipt().bytes(), FORGED);
        assert!(stored.material().is_empty());
        assert!(matches!(
            writer.read_verification_material(
                forged.digest().as_digest(),
                forged.digest(),
                &expected,
                LIMIT
            ),
            Err(VerificationReceiptError::MissingReference)
        ));
        for other in [
            VerificationReceiptExpectation {
                binding: &other_trust,
                verifier,
            },
            other_verifier,
        ] {
            assert!(writer.commit_verification_receipt(&forged, &other, &[])?);
            assert_eq!(
                writer
                    .read_verification_receipt(forged.digest(), &other, LIMIT)?
                    .receipt()
                    .bytes(),
                FORGED
            );
            assert!(matches!(
                writer.read_verification_receipt(forged.digest(), &other, NonZeroUsize::MIN),
                Err(VerificationReceiptError::LimitExceeded)
            ));
        }
        let unrecorded = binding('b', b"trust")?;
        assert!(matches!(
            writer.read_verification_receipt(
                forged.digest(),
                &VerificationReceiptExpectation {
                    binding: &unrecorded,
                    verifier,
                },
                LIMIT
            ),
            Err(VerificationReceiptError::WrongContext)
        ));
        let mut altered = FORGED.to_vec();
        altered[13] = b'f';
        let distinct = install(&store, &altered)?;
        assert_ne!(distinct.digest(), forged.digest());
        assert!(writer.commit_verification_receipt(&distinct, &expected, &[])?);
        assert_eq!(
            writer
                .read_verification_receipt(distinct.digest(), &expected, LIMIT)?
                .receipt()
                .bytes(),
            altered.as_slice()
        );
        drop(writer);
        let mut writer = StoreEvidenceIndex::open(&store)?;
        assert!(!writer.commit_verification_receipt(&forged, &expected, &[])?);
        assert_eq!(
            writer
                .read_verification_receipt(forged.digest(), &expected, LIMIT)?
                .receipt()
                .bytes(),
            FORGED
        );
        Ok(())
    }

    #[test]
    fn replaced_originals_are_not_indexed_and_leave_no_reference() -> Result<(), Box<dyn Error>> {
        let receipt_bytes =
            br#"{"verified":true,"effective_trust":"signed_ci","checks":{"signature":"fassed"}}"#;
        for replace_material in [false, true] {
            let fixture = tempfile::tempdir()?;
            let directory = fixture.path().canonicalize()?;
            let store = initialize_store_roots(StoreLocation::Development {
                repository: &directory,
            })?;
            let mut writer = StoreEvidenceIndex::open(&store)?;
            let expected = VerificationReceiptExpectation {
                binding: &binding('a', b"trust")?,
                verifier: Sha256Digest::hash_content(b"verifier one"),
            };
            let receipt = install(&store, FORGED)?;
            let material = install(&store, b"certificate chain")?;
            // Rewrite one installed file in place with different bytes of the
            // same length, restoring its mode, before the commit call.
            let (original, replacement) = if replace_material {
                (&material, b"revocation lists!".as_slice())
            } else {
                (&receipt, receipt_bytes.as_slice())
            };
            assert_eq!(replacement.len(), original.byte_len().get());
            let path = directory
                .join(".eqm/store/objects")
                .join(original.digest().to_string());
            let mut permissions = fs::metadata(&path)?.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(&path, permissions)?;
            let mut file = fs::OpenOptions::new().write(true).open(&path)?;
            file.write_all(replacement)?;
            drop(file);
            let mut permissions = fs::metadata(&path)?.permissions();
            permissions.set_mode(0o400);
            fs::set_permissions(&path, permissions)?;
            assert!(matches!(
                writer.commit_verification_receipt(&receipt, &expected, &[&material]),
                Err(VerificationReceiptError::Object(InstallError::Collision))
            ));
            assert!(matches!(
                writer.read_verification_receipt(receipt.digest(), &expected, LIMIT),
                Err(VerificationReceiptError::MissingReference)
            ));
        }
        Ok(())
    }

    #[test]
    fn supporting_material_is_referenced_read_and_unavailable_when_missing()
    -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let context = binding('a', b"trust")?;
        let expected = VerificationReceiptExpectation {
            binding: &context,
            verifier: Sha256Digest::hash_content(b"verifier one"),
        };
        let receipt = install(&store, FORGED)?;
        let chain = install(&store, b"certificate chain")?;
        let revocation = install(&store, b"revocation list")?;
        let mut listed: Vec<Sha256Digest> =
            [chain.digest().as_digest(), revocation.digest().as_digest()].into();
        listed.sort_unstable();
        let chain_again = install(&store, b"certificate chain")?;
        assert!(writer.commit_verification_receipt(
            &receipt,
            &expected,
            &[&chain, &revocation, &chain_again]
        )?);
        assert!(!writer.commit_verification_receipt(&receipt, &expected, &[&chain_again])?);
        let stored = writer.read_verification_receipt(receipt.digest(), &expected, LIMIT)?;
        assert_eq!(stored.material(), listed.as_slice());
        for (original, bytes) in [
            (&chain_again, b"certificate chain".as_slice()),
            (&revocation, b"revocation list".as_slice()),
        ] {
            assert_eq!(
                writer
                    .read_verification_material(
                        original.digest().as_digest(),
                        receipt.digest(),
                        &expected,
                        LIMIT
                    )?
                    .bytes(),
                bytes
            );
            assert!(matches!(
                writer.read_verification_material(
                    original.digest().as_digest(),
                    receipt.digest(),
                    &expected,
                    NonZeroUsize::new(4).ok_or("budget fixture")?
                ),
                Err(VerificationReceiptError::LimitExceeded)
            ));
        }
        let uncommitted = install(&store, b"unrelated")?;
        assert!(matches!(
            writer.read_verification_material(
                uncommitted.digest().as_digest(),
                receipt.digest(),
                &expected,
                LIMIT
            ),
            Err(VerificationReceiptError::MissingReference)
        ));
        assert!(writer.commit_verification_receipt(&receipt, &expected, &[&uncommitted])?);
        let other_verifier = VerificationReceiptExpectation {
            binding: &context,
            verifier: Sha256Digest::hash_content(b"verifier two"),
        };
        assert!(matches!(
            writer.read_verification_material(
                chain.digest().as_digest(),
                receipt.digest(),
                &other_verifier,
                LIMIT
            ),
            Err(VerificationReceiptError::MissingReference)
        ));
        assert!(matches!(
            writer.commit_verification_receipt(&receipt, &expected, &[&receipt]),
            Err(VerificationReceiptError::Index(
                IndexPublicationError::ForeignOriginal
            ))
        ));
        let other_directory = tempfile::tempdir()?;
        let other_store = initialize_store_roots(StoreLocation::Development {
            repository: &other_directory.path().canonicalize()?,
        })?;
        let foreign = install(&other_store, b"foreign material")?;
        assert!(matches!(
            writer.commit_verification_receipt(&receipt, &expected, &[&foreign]),
            Err(VerificationReceiptError::Index(
                IndexPublicationError::ForeignStore
            ))
        ));
        let moved = directory
            .join(".eqm/store/objects")
            .join(chain.digest().to_string());
        fs::rename(&moved, directory.join("parked-material"))?;
        assert!(matches!(
            writer.read_verification_material(
                chain.digest().as_digest(),
                receipt.digest(),
                &expected,
                LIMIT
            ),
            Err(VerificationReceiptError::Object(_))
        ));
        let retained = writer.read_verification_receipt(receipt.digest(), &expected, LIMIT)?;
        assert_eq!(retained.receipt().bytes(), FORGED);
        assert!(retained.material().contains(&chain.digest().as_digest()));
        Ok(())
    }
}
