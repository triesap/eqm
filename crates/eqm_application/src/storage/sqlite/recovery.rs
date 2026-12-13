//! Read-only recovery observations over committed references and retained files.

use super::publication::check_current_database;
use super::{IndexPublicationError, StoreEvidenceIndex, verify_schema};
use crate::storage::{
    InstallError,
    objects::{read_installed_original_with_exact_budget, same_original_state},
};
use eqm_domain::{MAX_RAW_EVIDENCE_BYTES, Sha256Digest};
use rusqlite::{Connection, TransactionBehavior};
use rustix::fs::{AtFlags, Dir, DirEntry, FileType, Stat, statat};
use rustix::io::Errno;
use rustix::process::geteuid;
use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::OsString;
use std::fmt::{self, Display, Formatter};
use std::fs::File;
use std::io;
use std::num::NonZeroUsize;
use std::os::unix::ffi::OsStringExt;

/// Private directory in which recovery recorded a name.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum RecoveryArea {
    /// Evidence upload staging.
    Staging,
    /// Installed evidence originals.
    Objects,
    /// SQLite index and bootstrap files.
    Index,
}

/// One observation. Names and lookup results do not grant reclaim or trust authority.
#[derive(Debug)]
pub enum RecoveryObservation {
    /// A staged original or index bootstrap artifact with unresolved liveness.
    Staged {
        /// The private directory containing the name.
        area: RecoveryArea,
        /// Exact basename observed in that directory.
        name: OsString,
    },
    /// A named installed object without a reference in the captured index view.
    OrphanCandidate(Sha256Digest),
    /// A committed reference whose installed original matched length and digest.
    Committed(Sha256Digest),
    /// A committed reference whose basename was absent when checked.
    MissingCommitted(Sha256Digest),
    /// A committed reference whose original could not be safely reopened and verified.
    InvalidCommitted {
        /// Digest asserted by the committed reference.
        digest: Sha256Digest,
        /// Exact failure returned by immutable-object validation.
        error: InstallError,
    },
    /// A name in the inspected directory with no recognized publication role.
    Unknown {
        /// The private directory containing the name.
        area: RecoveryArea,
        /// Exact basename observed in that directory.
        name: OsString,
    },
}

/// An inspection could not return its complete bounded observation set.
#[derive(Debug)]
pub enum RecoveryError {
    /// The index or retained namespace could not be used safely.
    Index(IndexPublicationError),
    /// A committed reference has incomplete or malformed index metadata.
    InvalidReference,
    /// The scan would exceed the caller's explicit entry or read limit.
    LimitExceeded,
    /// A filesystem directory could not be inspected.
    Io(io::Error),
}

impl Display for RecoveryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Index(error) => write!(formatter, "cannot inspect evidence index: {error}"),
            Self::InvalidReference => {
                formatter.write_str("committed original metadata is incomplete")
            }
            Self::LimitExceeded => formatter.write_str("recovery inspection exceeds its limit"),
            Self::Io(error) => write!(formatter, "cannot inspect publication files: {error}"),
        }
    }
}

impl Error for RecoveryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Index(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::InvalidReference | Self::LimitExceeded => None,
        }
    }
}

impl From<IndexPublicationError> for RecoveryError {
    fn from(error: IndexPublicationError) -> Self {
        Self::Index(error)
    }
}

impl From<rusqlite::Error> for RecoveryError {
    fn from(error: rusqlite::Error) -> Self {
        IndexPublicationError::from(error).into()
    }
}

fn take_entry(remaining: &mut usize) -> Result<(), RecoveryError> {
    *remaining = remaining
        .checked_sub(1)
        .ok_or(RecoveryError::LimitExceeded)?;
    Ok(())
}

fn committed_originals(
    snapshot: &Connection,
    remaining_entries: &mut usize,
) -> Result<BTreeMap<Sha256Digest, NonZeroUsize>, RecoveryError> {
    let mut statement = snapshot.prepare(
        "SELECT evidence.raw_digest,
                CASE WHEN attempt.id IS NOT NULL AND semantic.digest IS NOT NULL THEN raw.byte_length END
           FROM main.committed_evidence AS evidence
           LEFT JOIN main.execution_attempts AS attempt ON attempt.id = evidence.attempt_id
           LEFT JOIN main.evidence_originals AS original ON original.raw_digest = evidence.raw_digest
           LEFT JOIN main.semantic_objects AS semantic ON semantic.digest = original.semantic_digest
           LEFT JOIN main.raw_objects AS raw ON raw.digest = original.raw_digest
         UNION ALL
         SELECT supporting.raw_digest, raw.byte_length
           FROM main.supporting_originals AS supporting
           LEFT JOIN main.raw_objects AS raw ON raw.digest = supporting.raw_digest
         UNION ALL
         SELECT receipt.raw_digest, raw.byte_length
           FROM main.verification_receipts AS receipt
           LEFT JOIN main.raw_objects AS raw ON raw.digest = receipt.raw_digest
         UNION ALL
         SELECT material.material_digest, CASE WHEN receipt.raw_digest IS NOT NULL THEN raw.byte_length END
           FROM main.verification_material AS material
           LEFT JOIN main.verification_receipts AS receipt
             ON receipt.binding_digest = material.binding_digest
            AND receipt.verifier_digest = material.verifier_digest
            AND receipt.raw_digest = material.receipt_digest
           LEFT JOIN main.raw_objects AS raw ON raw.digest = material.material_digest
         UNION ALL
         SELECT archive.raw_digest, raw.byte_length
           FROM main.archive_originals AS archive
           LEFT JOIN main.raw_objects AS raw ON raw.digest = archive.raw_digest",
    )?;
    let mut rows = statement.query([])?;
    let mut originals = BTreeMap::new();
    while let Some(row) = rows.next()? {
        take_entry(remaining_entries)?;
        let raw: Vec<u8> = row.get(0)?;
        let length: Option<i64> = row.get(1)?;
        let digest = Sha256Digest::from_bytes(
            raw.try_into()
                .map_err(|_| RecoveryError::InvalidReference)?,
        );
        let length = length
            .and_then(|length| usize::try_from(length).ok())
            .and_then(NonZeroUsize::new)
            .filter(|length| length.get() <= MAX_RAW_EVIDENCE_BYTES)
            .ok_or(RecoveryError::InvalidReference)?;
        originals.insert(digest, length);
    }
    Ok(originals)
}

pub(super) fn is_staging_name(name: &[u8], prefix: &[u8], index: bool) -> bool {
    let Some(rest) = name.strip_prefix(prefix) else {
        return false;
    };
    let Some((nonce, suffix)) = rest.split_at_checked(16) else {
        return false;
    };
    nonce
        .iter()
        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        && (suffix.is_empty() || (index && matches!(suffix, b"-journal" | b"-wal" | b"-shm")))
}

fn observe_name(
    directory: &File,
    area: RecoveryArea,
    entry: &DirEntry,
    committed: &BTreeMap<Sha256Digest, NonZeroUsize>,
    exact_committed_names: &mut BTreeMap<Sha256Digest, Option<Stat>>,
) -> Result<Option<RecoveryObservation>, RecoveryError> {
    let name = entry.file_name();
    let bytes = name.to_bytes();
    let normalized_name = || OsString::from_vec(bytes.to_vec());
    let observation = match area {
        RecoveryArea::Staging if is_staging_name(bytes, b"stage-", false) => {
            RecoveryObservation::Staged {
                area,
                name: normalized_name(),
            }
        }
        RecoveryArea::Index if is_staging_name(bytes, b"stage-index-", true) => {
            RecoveryObservation::Staged {
                area,
                name: normalized_name(),
            }
        }
        RecoveryArea::Index
            if matches!(
                bytes,
                b"evidence.sqlite3" | b"evidence.sqlite3-wal" | b"evidence.sqlite3-shm"
            ) =>
        {
            return Ok(None);
        }
        RecoveryArea::Objects => {
            let digest = name
                .to_str()
                .ok()
                .and_then(|name| name.parse::<Sha256Digest>().ok());
            if let Some(digest) = digest.filter(|digest| digest.to_string().as_bytes() == bytes) {
                if committed.contains_key(&digest) {
                    let observed = match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(state) if state.st_ino == entry.ino() => Some(state),
                        Ok(_) | Err(Errno::NOENT) => None,
                        Err(error) => return Err(RecoveryError::Io(error.into())),
                    };
                    exact_committed_names.insert(digest, observed);
                    return Ok(None);
                }
                match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat)
                        if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                            && stat.st_mode & 0o777 == 0o400
                            && stat.st_uid == geteuid().as_raw() =>
                    {
                        return Ok(Some(RecoveryObservation::OrphanCandidate(digest)));
                    }
                    Ok(_) | Err(Errno::NOENT) => {}
                    Err(error) => return Err(RecoveryError::Io(error.into())),
                }
            }
            RecoveryObservation::Unknown {
                area,
                name: normalized_name(),
            }
        }
        _ => RecoveryObservation::Unknown {
            area,
            name: normalized_name(),
        },
    };
    Ok(Some(observation))
}

/// Classifies interrupted publication without modifying evidence or the index.
///
/// The reference list comes from one committed index snapshot. File observations
/// follow that snapshot and can race independent staging and installation.
/// Orphan candidates are never proof of inactivity or permission to reclaim.
/// The entry budget covers every directory entry and committed reference visited.
/// The byte budget covers committed originals read to confirm length and digest.
pub fn inspect_interrupted_publication(
    index: &mut StoreEvidenceIndex<'_>,
    max_entries: NonZeroUsize,
    max_bytes: NonZeroUsize,
) -> Result<Vec<RecoveryObservation>, RecoveryError> {
    inspect_publication(index, max_entries, max_bytes, || Ok(()))
}

fn inspect_publication(
    index: &mut StoreEvidenceIndex<'_>,
    max_entries: NonZeroUsize,
    max_bytes: NonZeroUsize,
    after_reading_originals: impl FnOnce() -> io::Result<()>,
) -> Result<Vec<RecoveryObservation>, RecoveryError> {
    let _deadline = index.deadline.start(index.busy_budget().duration());
    let store = index.store;
    check_current_database(store, &index.database, &index.index.connection)?;
    let mut remaining_entries = max_entries.get();
    let committed = {
        let snapshot = index
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        verify_schema(&snapshot).map_err(IndexPublicationError::from)?;
        let committed = committed_originals(&snapshot, &mut remaining_entries)?;
        snapshot.commit()?;
        committed
    };
    let mut referenced = Vec::with_capacity(committed.len());
    let mut remaining_bytes = max_bytes.get();
    for (&digest, &length) in &committed {
        match statat(
            store.objects(),
            digest.to_string().as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(_) => {}
            Err(Errno::NOENT) => {
                referenced.push((digest, None));
                continue;
            }
            Err(error) => return Err(RecoveryError::Io(error.into())),
        }
        remaining_bytes = remaining_bytes
            .checked_sub(length.get())
            .ok_or(RecoveryError::LimitExceeded)?;
        referenced.push((
            digest,
            Some(read_installed_original_with_exact_budget(
                store, digest, length,
            )),
        ));
    }
    after_reading_originals().map_err(RecoveryError::Io)?;
    let mut files = Vec::new();
    let mut exact_committed_names = BTreeMap::new();
    for (area, directory) in [
        (RecoveryArea::Staging, store.staging()),
        (RecoveryArea::Objects, store.objects()),
        (RecoveryArea::Index, store.index()),
    ] {
        for entry in Dir::read_from(directory).map_err(|error| RecoveryError::Io(error.into()))? {
            let entry = entry.map_err(|error| RecoveryError::Io(error.into()))?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            take_entry(&mut remaining_entries)?;
            if let Some(observation) = observe_name(
                directory,
                area,
                &entry,
                &committed,
                &mut exact_committed_names,
            )? {
                files.push((area, name.to_bytes().to_vec(), observation));
            }
        }
    }
    files.sort_unstable_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
    check_current_database(store, &index.database, &index.index.connection)?;
    Ok(files
        .into_iter()
        .map(|(_, _, observation)| observation)
        .chain(referenced.into_iter().map(|(digest, validated)| {
            // Lookup can accept case aliases. Exact spelling and file state
            // must both agree with the handle used to hash the bytes.
            match (validated, exact_committed_names.get(&digest)) {
                (None, _) | (_, None) => RecoveryObservation::MissingCommitted(digest),
                (Some(Ok(before)), Some(Some(after))) if same_original_state(&before, after) => {
                    RecoveryObservation::Committed(digest)
                }
                (Some(Err(error)), Some(_)) => {
                    RecoveryObservation::InvalidCommitted { digest, error }
                }
                (Some(Ok(_)), Some(_)) => RecoveryObservation::InvalidCommitted {
                    digest,
                    error: InstallError::UnsafeEntry,
                },
            }
        }))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{
        StoreLocation, StoreRoots, initialize_store_roots, install_staged_evidence_object,
        stage_evidence_object,
    };
    use rusqlite::params;
    use std::fs;
    use std::io::{Seek, Write};
    use std::os::unix::fs::symlink;

    fn limit(value: usize) -> Result<NonZeroUsize, Box<dyn Error>> {
        NonZeroUsize::new(value).ok_or_else(|| "fixture limit is zero".into())
    }

    fn install(store: &StoreRoots, bytes: &[u8]) -> Result<Sha256Digest, Box<dyn Error>> {
        let mut input = tempfile::tempfile()?;
        input.write_all(bytes)?;
        let staged = stage_evidence_object(store, &input, limit(bytes.len())?)?;
        Ok(install_staged_evidence_object(&staged)?
            .digest()
            .as_digest())
    }

    #[test]
    fn interrupted_publication_is_classified_without_mutation() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let namespace = root.join(".eqm/store");
        let mut input = tempfile::tempfile()?;
        input.write_all(b"an active staging original")?;
        input.rewind()?;
        let staged = stage_evidence_object(&store, &input, limit(64)?)?;
        let stage_name = fs::read_dir(namespace.join("staging"))?
            .next()
            .ok_or("stage file")??
            .file_name();
        let bootstrap = "stage-index-aabbccddeeff0011";
        fs::write(
            store.index_directory()?.join(bootstrap),
            b"bootstrap fixture",
        )?;
        let orphan = install(&store, b"durably installed but not indexed")?;
        let evidence = install(&store, b"evidence result")?;
        let supporting = install(&store, b"supporting original")?;
        let receipt = install(&store, b"verification receipt")?;
        let material = install(&store, b"verification material")?;
        let corrupt = install(&store, b"damaged supporting original")?;
        let substitute = install(&store, b"tamaged supporting original")?;
        let objects = namespace.join("objects");
        fs::rename(
            objects.join(material.to_string()),
            root.join("missing-material"),
        )?;
        fs::rename(
            objects.join(substitute.to_string()),
            objects.join(corrupt.to_string()),
        )?;
        let symbolic_digest = Sha256Digest::hash_content(b"unexpected link");
        symlink(
            root.join("missing-material"),
            objects.join(symbolic_digest.to_string()),
        )?;

        // Populate each durable reference family. Byte validation is the
        // recovery boundary; these schema fixtures make no evidence claims.
        let database = &index.index.connection;
        for (digest, bytes) in [
            (evidence, b"evidence result".as_slice()),
            (supporting, b"supporting original".as_slice()),
            (receipt, b"verification receipt".as_slice()),
            (material, b"verification material".as_slice()),
            (corrupt, b"damaged supporting original".as_slice()),
        ] {
            database.execute(
                "INSERT INTO raw_objects VALUES (?1, ?2)",
                params![digest.as_bytes(), i64::try_from(bytes.len())?],
            )?;
        }
        database.execute_batch(
            "INSERT INTO semantic_objects VALUES (zeroblob(32));
             INSERT INTO execution_attempts VALUES (1, X'01', 'plan', 'campaign', 'run', 'case', 'attempt');",
        )?;
        database.execute(
            "INSERT INTO evidence_originals VALUES (?1, zeroblob(32))",
            [evidence.as_bytes()],
        )?;
        database.execute(
            "INSERT INTO committed_evidence VALUES (1, ?1)",
            [evidence.as_bytes()],
        )?;
        for digest in [supporting, corrupt] {
            database.execute(
                "INSERT INTO supporting_originals VALUES (1, zeroblob(32), zeroblob(32), ?1)",
                [digest.as_bytes()],
            )?;
        }
        database.execute(
            "INSERT INTO verification_receipts VALUES (zeroblob(32), zeroblob(32), ?1)",
            [receipt.as_bytes()],
        )?;
        database.execute(
            "INSERT INTO verification_material VALUES (zeroblob(32), zeroblob(32), ?1, ?2)",
            params![receipt.as_bytes(), material.as_bytes()],
        )?;

        let inspected = inspect_interrupted_publication(&mut index, limit(100)?, limit(4096)?)?;
        for digest in [evidence, supporting, receipt] {
            assert!(inspected.iter().any(
                |item| matches!(item, RecoveryObservation::Committed(value) if *value == digest)
            ));
        }
        assert!(inspected.iter().any(|item| matches!(item, RecoveryObservation::Staged { area: RecoveryArea::Staging, name } if *name == stage_name)));
        assert!(inspected.iter().any(|item| matches!(item, RecoveryObservation::Staged { area: RecoveryArea::Index, name } if name == bootstrap)));
        assert!(inspected.iter().any(
            |item| matches!(item, RecoveryObservation::OrphanCandidate(value) if *value == orphan)
        ));
        assert!(inspected.iter().any(|item| matches!(item, RecoveryObservation::MissingCommitted(value) if *value == material)));
        assert!(inspected.iter().any(|item| matches!(item, RecoveryObservation::InvalidCommitted { digest, error: InstallError::Collision } if *digest == corrupt)));
        assert!(inspected.iter().any(|item| matches!(item, RecoveryObservation::Unknown { area: RecoveryArea::Objects, name } if name == &OsString::from(symbolic_digest.to_string()))));
        assert_eq!(inspected.len(), 9);
        assert!(matches!(
            inspect_interrupted_publication(&mut index, limit(1)?, limit(4096)?),
            Err(RecoveryError::LimitExceeded)
        ));
        assert!(matches!(
            inspect_interrupted_publication(&mut index, limit(100)?, limit(1)?),
            Err(RecoveryError::LimitExceeded)
        ));
        assert_eq!(
            staged.read_original()?.bytes(),
            b"an active staging original"
        );
        assert_eq!(
            fs::read(objects.join(orphan.to_string()))?,
            b"durably installed but not indexed"
        );
        assert_eq!(
            fs::read(store.index_directory()?.join(bootstrap))?,
            b"bootstrap fixture"
        );
        assert!(!objects.join(material.to_string()).exists());
        assert_eq!(
            fs::read(objects.join(corrupt.to_string()))?,
            b"tamaged supporting original"
        );
        let references: i64 = index.index.connection.query_row(
            "SELECT count(*) FROM main.raw_objects",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(references, 5);
        Ok(())
    }

    #[test]
    fn an_unresolved_index_refuses_orphan_classification() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let original = install(&store, b"installed original")?;
        index
            .index
            .connection
            .pragma_update(None, "foreign_keys", false)?;
        index.index.connection.execute(
            "INSERT INTO supporting_originals VALUES (1, zeroblob(32), zeroblob(32), ?1)",
            [original.as_bytes()],
        )?;
        index
            .index
            .connection
            .pragma_update(None, "foreign_keys", true)?;
        assert!(matches!(
            inspect_interrupted_publication(&mut index, limit(100)?, limit(4096)?),
            Err(RecoveryError::InvalidReference)
        ));

        let database = &index.index.connection;
        database.pragma_update(None, "foreign_keys", false)?;
        database.execute_batch(
            "DELETE FROM supporting_originals;
             INSERT INTO execution_attempts VALUES (1, X'01', 'plan', 'campaign', 'run', 'case', 'attempt');",
        )?;
        database.execute(
            "INSERT INTO raw_objects VALUES (?1, 18)",
            [original.as_bytes()],
        )?;
        database.execute(
            "INSERT INTO evidence_originals VALUES (?1, zeroblob(32))",
            [original.as_bytes()],
        )?;
        database.execute(
            "INSERT INTO committed_evidence VALUES (1, ?1)",
            [original.as_bytes()],
        )?;
        database.pragma_update(None, "foreign_keys", true)?;
        assert!(matches!(
            inspect_interrupted_publication(&mut index, limit(100)?, limit(4096)?),
            Err(RecoveryError::InvalidReference)
        ));
        Ok(())
    }

    #[test]
    fn a_case_alias_cannot_satisfy_a_committed_reference() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let bytes = b"installed original";
        let original = install(&store, bytes)?;
        index.index.connection.execute(
            "INSERT INTO raw_objects VALUES (?1, ?2)",
            params![original.as_bytes(), i64::try_from(bytes.len())?],
        )?;
        index.index.connection.execute(
            "INSERT INTO supporting_originals VALUES (1, zeroblob(32), zeroblob(32), ?1)",
            [original.as_bytes()],
        )?;
        let objects = root.join(".eqm/store/objects");
        let intermediate = root.join("parked-fixture");
        let alias = original.to_string().to_ascii_uppercase();
        fs::rename(objects.join(original.to_string()), &intermediate)?;
        fs::rename(intermediate, objects.join(&alias))?;
        let observed =
            inspect_interrupted_publication(&mut index, limit(100)?, limit(bytes.len())?)?;
        assert_eq!(observed.len(), 2);
        assert!(observed.iter().any(|item| matches!(item, RecoveryObservation::MissingCommitted(digest) if *digest == original)));
        assert!(observed.iter().any(|item| matches!(item, RecoveryObservation::Unknown { area: RecoveryArea::Objects, name } if name == alias.as_str())));
        assert_eq!(fs::read(objects.join(alias))?, bytes);
        Ok(())
    }

    #[test]
    fn a_replacement_after_hashing_cannot_inherit_the_verified_observation()
    -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let original = install(&store, b"first")?;
        let replacement = install(&store, b"other")?;
        index.index.connection.execute(
            "INSERT INTO raw_objects VALUES (?1, 5)",
            [original.as_bytes()],
        )?;
        index.index.connection.execute(
            "INSERT INTO supporting_originals VALUES (1, zeroblob(32), zeroblob(32), ?1)",
            [original.as_bytes()],
        )?;
        let objects = root.join(".eqm/store/objects");
        let original_path = objects.join(original.to_string());
        let replacement_path = objects.join(replacement.to_string());
        let observed = inspect_publication(&mut index, limit(100)?, limit(5)?, || {
            fs::rename(&original_path, root.join("parked-original"))?;
            fs::rename(replacement_path, &original_path)
        })?;
        assert!(matches!(
            observed.as_slice(),
            [RecoveryObservation::InvalidCommitted { digest, error: InstallError::UnsafeEntry }]
                if *digest == original
        ));
        assert_eq!(fs::read(original_path)?, b"other");
        assert_eq!(fs::read(root.join("parked-original"))?, b"first");
        Ok(())
    }
}
