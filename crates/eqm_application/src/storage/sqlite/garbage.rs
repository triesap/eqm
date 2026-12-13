//! Explicit retention and reclamation for unreferenced evidence files.

use super::contention::data_version;
use super::publication::check_current_database;
use super::recovery::is_staging_name;
use super::{IndexPublicationError, LeaseError, LeasePolicy, StoreEvidenceIndex, verify_schema};
use crate::storage::{
    InstallError, StoreRoots,
    objects::{read_installed_original_with_exact_budget, same_original_state},
};
use eqm_domain::{MAX_RAW_EVIDENCE_BYTES, Sha256Digest, UtcInstant};
use rusqlite::{OptionalExtension, TransactionBehavior};
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, Stat, fchmod, fstat, fsync, ftruncate,
    openat, renameat_with, statat,
};
use rustix::io::Errno;
use rustix::process::geteuid;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs::File;
use std::io;
use std::num::NonZeroUsize;
use std::time::Duration;

/// Policy class authorized by the caller for the exact selected artifact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetentionClass {
    /// Private, incomplete local publication work.
    TemporaryWork,
    /// Long-lived evidence for a release.
    ReleaseEvidence,
    /// Original bytes carrying a signature.
    SignedOriginal,
    /// Evidence used to verify another original.
    VerificationMaterial,
    /// Recorded execution or diagnostic output.
    Log,
    /// Other attached evidence material.
    Attachment,
}

/// Action allowed by one explicitly configured retention class.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetentionRule {
    /// Keep the class even when the artifact is unreachable.
    Preserve,
    /// Allow reclaim of an unreachable artifact of at least this age.
    ReclaimAfter(Duration),
}

/// Owner policy for all storage classes. No retention period is implicit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetentionPolicy {
    /// Private temporary publication work.
    pub temporary_work: RetentionRule,
    /// Release evidence.
    pub release_evidence: RetentionRule,
    /// Original signed payloads.
    pub signed_original: RetentionRule,
    /// Verification material.
    pub verification_material: RetentionRule,
    /// Execution logs.
    pub log: RetentionRule,
    /// Attachments.
    pub attachment: RetentionRule,
}

impl RetentionPolicy {
    fn rule(self, class: RetentionClass) -> RetentionRule {
        match class {
            RetentionClass::TemporaryWork => self.temporary_work,
            RetentionClass::ReleaseEvidence => self.release_evidence,
            RetentionClass::SignedOriginal => self.signed_original,
            RetentionClass::VerificationMaterial => self.verification_material,
            RetentionClass::Log => self.log,
            RetentionClass::Attachment => self.attachment,
        }
    }
}

/// Exact target of one explicitly authorized reclamation operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReclamationTarget<'a> {
    /// A raw digest selecting one installed store entry.
    Original(Sha256Digest),
    /// One native evidence staging basename. Index bootstraps are excluded.
    Staged(&'a str),
}

/// One reclamation request from the store owner.
pub struct ReclamationRequest<'a> {
    /// The exact target to inspect and conditionally remove.
    pub target: ReclamationTarget<'a>,
    /// Class assigned to the target by authorized operator configuration.
    pub class: RetentionClass,
    /// Complete retention policy.
    pub retention: RetentionPolicy,
    /// Lease validation and reconciliation bounds.
    pub leases: LeasePolicy,
    /// One canonical time for age and lease validation.
    pub now: UtcInstant,
    /// Bound on directory entries and on the combined indexed reference rows.
    pub max_entries: NonZeroUsize,
    /// Bound on the exact installed original read before reclaiming it.
    pub max_original_bytes: NonZeroUsize,
}

/// Reclamation completed or intentionally preserved an artifact.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReclamationOutcome {
    /// The eligible payload was freed and its original name is absent.
    Reclaimed {
        /// Private basename of the empty marker left by descriptor-bound reclaim.
        marker: String,
    },
    /// The exact target name was absent.
    Absent,
    /// Policy keeps this class irrespective of age or reachability.
    PreservedClass,
    /// An index reference still protects the original.
    Referenced,
    /// The file has not reached the minimum age for its class.
    TooYoung,
}

/// Reclamation stopped without an affirmative removal result.
#[derive(Debug)]
pub enum ReclamationError {
    /// The requested target or class does not describe an evidence artifact.
    InvalidTarget,
    /// The exact target changed or cannot be safely removed.
    UnsafeArtifact,
    /// The directory scan or file would exceed the request's bound.
    LimitExceeded,
    /// Native or durable liveness could not be excluded.
    Lease(LeaseError),
    /// The evidence index could not be validated.
    Index(IndexPublicationError),
    /// The installed original did not pass exact byte validation.
    Original(InstallError),
    /// A filesystem operation could not be completed.
    Io(io::Error),
    /// A detached file was retained under this private staging basename.
    RecoveryRequired(String),
}

impl Display for ReclamationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTarget => formatter.write_str("invalid reclamation target or class"),
            Self::UnsafeArtifact => formatter.write_str("reclamation target changed or is unsafe"),
            Self::LimitExceeded => formatter.write_str("reclamation exceeds its inspection bound"),
            Self::Lease(error) => write!(formatter, "cannot exclude evidence store users: {error}"),
            Self::Index(error) => write!(
                formatter,
                "cannot validate reclamation index state: {error}"
            ),
            Self::Original(error) => {
                write!(formatter, "cannot verify reclamation original: {error}")
            }
            Self::Io(error) => write!(
                formatter,
                "cannot complete reclamation filesystem operation: {error}"
            ),
            Self::RecoveryRequired(name) => write!(
                formatter,
                "detached reclamation artifact needs recovery in staging: {name}"
            ),
        }
    }
}

impl Error for ReclamationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Lease(error) => Some(error),
            Self::Index(error) => Some(error),
            Self::Original(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<IndexPublicationError> for ReclamationError {
    fn from(error: IndexPublicationError) -> Self {
        Self::Index(error)
    }
}

impl From<rusqlite::Error> for ReclamationError {
    fn from(error: rusqlite::Error) -> Self {
        IndexPublicationError::from(error).into()
    }
}

fn io_error(error: Errno) -> ReclamationError {
    ReclamationError::Io(error.into())
}

fn exact_entry(
    directory: &File,
    basename: &str,
    limit: NonZeroUsize,
) -> Result<Option<Stat>, ReclamationError> {
    let mut remaining = limit.get();
    for entry in Dir::read_from(directory).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        remaining = remaining
            .checked_sub(1)
            .ok_or(ReclamationError::LimitExceeded)?;
        if name.to_bytes() == basename.as_bytes() {
            let state = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io_error)?;
            if entry.ino() != state.st_ino
                || FileType::from_raw_mode(state.st_mode) != FileType::RegularFile
                || state.st_uid != geteuid().as_raw()
                || state.st_nlink != 1
            {
                return Err(ReclamationError::UnsafeArtifact);
            }
            return Ok(Some(state));
        }
    }
    Ok(None)
}

fn expired_by_age(state: &Stat, now: UtcInstant, minimum: Duration) -> bool {
    let age = (i128::from(now.unix_seconds()) - i128::from(state.st_mtime)) * 1_000_000_000
        + i128::from(now.subsec_nanos())
        - i128::from(state.st_mtime_nsec);
    u128::try_from(age).is_ok_and(|age| age >= minimum.as_nanos())
}

fn reference_and_length(
    snapshot: &rusqlite::Connection,
    digest: Sha256Digest,
) -> Result<(bool, Option<i64>), ReclamationError> {
    let raw = digest.as_bytes();
    let referenced = snapshot.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM main.evidence_originals WHERE raw_digest = ?1
             UNION ALL SELECT 1 FROM main.committed_evidence WHERE raw_digest = ?1
             UNION ALL SELECT 1 FROM main.evidence_coordinates WHERE raw_digest = ?1
             UNION ALL SELECT 1 FROM main.supporting_originals WHERE raw_digest = ?1
             UNION ALL SELECT 1 FROM main.verification_receipts WHERE raw_digest = ?1
             UNION ALL SELECT 1 FROM main.verification_material WHERE material_digest = ?1
             UNION ALL SELECT 1 FROM main.verification_material WHERE receipt_digest = ?1
             UNION ALL SELECT 1 FROM main.archive_originals WHERE raw_digest = ?1
         )",
        [raw],
        |row| row.get(0),
    )?;
    let length = snapshot
        .query_row(
            "SELECT byte_length FROM main.raw_objects WHERE digest = ?1",
            [raw],
            |row| row.get(0),
        )
        .optional()?;
    Ok((referenced, length))
}

fn validate_index_row_bound(
    snapshot: &rusqlite::Connection,
    limit: NonZeroUsize,
) -> Result<(), ReclamationError> {
    let limit = i64::try_from(limit.get())
        .ok()
        .and_then(|limit| limit.checked_add(1))
        .ok_or(ReclamationError::LimitExceeded)?;
    let count: i64 = snapshot.query_row(
        "SELECT count(*) FROM (
             SELECT 1 FROM main.raw_objects
             UNION ALL SELECT 1 FROM main.evidence_originals
             UNION ALL SELECT 1 FROM main.committed_evidence
             UNION ALL SELECT 1 FROM main.evidence_coordinates
             UNION ALL SELECT 1 FROM main.supporting_originals
             UNION ALL SELECT 1 FROM main.verification_receipts
             UNION ALL SELECT 1 FROM main.verification_material
             UNION ALL SELECT 1 FROM main.archive_originals
             LIMIT ?1
         )",
        [limit],
        |row| row.get(0),
    )?;
    if count >= limit {
        return Err(ReclamationError::LimitExceeded);
    }
    Ok(())
}

/// The retained source name and the isolated name used before committing metadata.
struct ReclamationMove<'a> {
    staging: &'a File,
    detached: String,
}

impl ReclamationMove<'_> {
    fn recovery_required(&self) -> ReclamationError {
        ReclamationError::RecoveryRequired(self.detached.clone())
    }

    fn check_detached(&self, expected: &Stat) -> Result<(), ReclamationError> {
        let state = statat(
            self.staging,
            self.detached.as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|_| self.recovery_required())?;
        if !same_original_state(&state, expected) {
            return Err(self.recovery_required());
        }
        Ok(())
    }

    fn reclaim_payload(
        &self,
        expected: &Stat,
        before_truncate: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), ReclamationError> {
        self.check_detached(expected)?;
        let flags = OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
        let open = |mode| {
            openat(
                self.staging,
                self.detached.as_str(),
                flags | mode,
                Mode::empty(),
            )
            .map_err(|_| self.recovery_required())
        };
        let checked = open(OFlags::RDONLY)?;
        let state = fstat(&checked).map_err(|_| self.recovery_required())?;
        if !same_original_state(expected, &state) {
            return Err(self.recovery_required());
        }
        let read_only = state.st_mode & 0o200 == 0;
        if read_only {
            fchmod(&checked, Mode::RUSR | Mode::WUSR).map_err(|_| self.recovery_required())?;
        }
        let writable = open(OFlags::WRONLY);
        if read_only {
            // Restore the original mode even if the writable open failed.
            fchmod(&checked, Mode::RUSR).map_err(|_| self.recovery_required())?;
        }
        let writable = writable?;
        let state = fstat(&writable).map_err(|_| self.recovery_required())?;
        if !same_detached_original(expected, &state) {
            return Err(self.recovery_required());
        }
        before_truncate().map_err(ReclamationError::Io)?;
        let current = fstat(&writable).map_err(|_| self.recovery_required())?;
        if current.st_nlink != 1 || !same_original_state(&state, &current) {
            return Err(self.recovery_required());
        }
        self.check_detached(&current)?;
        // A pathname unlink can remove a replacement. Free the payload
        // through the validated descriptor and keep the empty private marker.
        ftruncate(&writable, 0).map_err(|_| self.recovery_required())?;
        fsync(&writable).map_err(|_| self.recovery_required())?;
        let empty = fstat(&writable).map_err(|_| self.recovery_required())?;
        if empty.st_nlink != 1 || empty.st_size != 0 {
            return Err(self.recovery_required());
        }
        self.check_detached(&empty)
    }
}

// rename updates ctime on some filesystems. Other file metadata and the inode
// must remain the same across the move into the private staging name.
fn same_detached_original(before: &Stat, after: &Stat) -> bool {
    (
        before.st_dev,
        before.st_ino,
        before.st_uid,
        before.st_mode,
        before.st_size,
        before.st_nlink,
        before.st_mtime,
        before.st_mtime_nsec,
    ) == (
        after.st_dev,
        after.st_ino,
        after.st_uid,
        after.st_mode,
        after.st_size,
        after.st_nlink,
        after.st_mtime,
        after.st_mtime_nsec,
    )
}

impl StoreEvidenceIndex<'_> {
    /// Conditionally reclaims one explicitly chosen, unreachable artifact.
    ///
    /// The caller supplies authoritative class and retention policy. Every
    /// current index reference protects its original regardless of that rule.
    /// Work is excluded for the entire operation. A failed move or metadata
    /// update retains the payload in its initial or reported recovery location.
    /// Successful reclamation leaves an empty marker in private staging.
    pub fn reclaim_eligible_artifact(
        &mut self,
        request: &ReclamationRequest<'_>,
    ) -> Result<ReclamationOutcome, ReclamationError> {
        self.reclaim_with(request, |_, _| Ok(()), |_| Ok(()))
    }

    fn reclaim_with(
        &mut self,
        request: &ReclamationRequest<'_>,
        after_move: impl FnOnce(&StoreRoots, &str) -> io::Result<()>,
        before_commit: impl FnOnce(&StoreRoots) -> io::Result<()>,
    ) -> Result<ReclamationOutcome, ReclamationError> {
        let store = self.store;
        let (directory, basename, raw) = match request.target {
            ReclamationTarget::Original(digest) => {
                (store.objects(), digest.to_string(), Some(digest))
            }
            ReclamationTarget::Staged(name) => {
                if request.class != RetentionClass::TemporaryWork
                    || !is_staging_name(name.as_bytes(), b"stage-", false)
                {
                    return Err(ReclamationError::InvalidTarget);
                }
                (store.staging(), name.to_owned(), None)
            }
        };
        let RetentionRule::ReclaimAfter(minimum) = request.retention.rule(request.class) else {
            return Ok(ReclamationOutcome::PreservedClass);
        };
        let _deadline = self.deadline.start(self.busy_budget().duration());
        check_current_database(store, &self.database, &self.index.connection)?;
        let stamp = data_version(&self.index.connection)?;
        let _guard = self
            .reclamation_guard(request.now, request.leases)
            .map_err(ReclamationError::Lease)?;
        let mut expected_length = None;
        if let Some(raw) = raw {
            let snapshot = self
                .index
                .connection
                .transaction_with_behavior(TransactionBehavior::Deferred)?;
            verify_schema(&snapshot).map_err(IndexPublicationError::from)?;
            validate_index_row_bound(&snapshot, request.max_entries)?;
            let (referenced, length) = reference_and_length(&snapshot, raw)?;
            snapshot.commit()?;
            if referenced {
                return Ok(ReclamationOutcome::Referenced);
            }
            expected_length = length;
        }
        let Some(state) = exact_entry(directory, &basename, request.max_entries)? else {
            return Ok(ReclamationOutcome::Absent);
        };
        if !expired_by_age(&state, request.now, minimum) {
            return Ok(ReclamationOutcome::TooYoung);
        }
        if let Some(raw) = raw {
            let length = usize::try_from(state.st_size)
                .ok()
                .and_then(NonZeroUsize::new)
                .ok_or(ReclamationError::UnsafeArtifact)?;
            if length > request.max_original_bytes || length.get() > MAX_RAW_EVIDENCE_BYTES {
                return Err(ReclamationError::LimitExceeded);
            }
            if expected_length.is_some_and(|expected| expected != state.st_size) {
                return Err(ReclamationError::UnsafeArtifact);
            }
            let checked = read_installed_original_with_exact_budget(store, raw, length)
                .map_err(ReclamationError::Original)?;
            if !same_original_state(&state, &checked) {
                return Err(ReclamationError::UnsafeArtifact);
            }
        } else if !matches!(state.st_mode & 0o777, 0o400 | 0o600) {
            return Err(ReclamationError::UnsafeArtifact);
        }
        let nonce = getrandom::u64()
            .map_err(|error| ReclamationError::Io(io::Error::other(error.to_string())))?;
        let transfer = ReclamationMove {
            staging: store.staging(),
            detached: format!("reclaim-{nonce:016x}-{basename}"),
        };
        let mut detached = false;
        let updated = (|| -> Result<Stat, ReclamationError> {
            let writer = self
                .index
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            if data_version(&writer)? != stamp {
                return Err(IndexPublicationError::Busy.into());
            }
            verify_schema(&writer).map_err(IndexPublicationError::from)?;
            check_current_database(store, &self.database, &writer)?;
            let current = statat(directory, basename.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(io_error)?;
            if !same_original_state(&current, &state) {
                return Err(ReclamationError::UnsafeArtifact);
            }
            renameat_with(
                directory,
                basename.as_str(),
                transfer.staging,
                transfer.detached.as_str(),
                RenameFlags::NOREPLACE,
            )
            .map_err(io_error)?;
            detached = true;
            after_move(store, &transfer.detached).map_err(ReclamationError::Io)?;
            let moved = statat(
                transfer.staging,
                transfer.detached.as_str(),
                AtFlags::SYMLINK_NOFOLLOW,
            )
            .map_err(io_error)?;
            if !same_detached_original(&current, &moved) {
                return Err(ReclamationError::UnsafeArtifact);
            }
            fsync(transfer.staging).map_err(io_error)?;
            if raw.is_some() {
                fsync(directory).map_err(io_error)?;
            }
            if let Some(digest) = raw {
                writer.execute(
                    "DELETE FROM main.raw_objects WHERE digest = ?1",
                    [digest.as_bytes()],
                )?;
            }
            before_commit(store).map_err(ReclamationError::Io)?;
            check_current_database(store, &self.database, &writer)?;
            writer.commit()?;
            Ok(moved)
        })();
        match updated {
            Ok(moved) => {
                match statat(directory, basename.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                    Err(Errno::NOENT) => {}
                    Ok(_) | Err(_) => return Err(transfer.recovery_required()),
                }
                transfer.reclaim_payload(&moved, || Ok(()))?;
            }
            Err(_) if detached => return Err(transfer.recovery_required()),
            Err(error) => return Err(error),
        }
        Ok(ReclamationOutcome::Reclaimed {
            marker: transfer.detached,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{
        StoreLocation, initialize_store_roots, install_staged_evidence_object,
        stage_evidence_object,
    };
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    type BoxError = Box<dyn Error>;

    fn limit(value: usize) -> Result<NonZeroUsize, BoxError> {
        NonZeroUsize::new(value).ok_or_else(|| "fixture bound is zero".into())
    }

    fn request(
        target: ReclamationTarget<'_>,
        class: RetentionClass,
    ) -> Result<ReclamationRequest<'_>, BoxError> {
        Ok(ReclamationRequest {
            target,
            class,
            retention: RetentionPolicy {
                temporary_work: RetentionRule::ReclaimAfter(Duration::ZERO),
                release_evidence: RetentionRule::Preserve,
                signed_original: RetentionRule::Preserve,
                verification_material: RetentionRule::Preserve,
                log: RetentionRule::ReclaimAfter(Duration::ZERO),
                attachment: RetentionRule::Preserve,
            },
            leases: LeasePolicy::new(limit(10)?, Duration::from_secs(30))?,
            now: "2036-01-01T00:00:00Z".parse()?,
            max_entries: limit(100)?,
            max_original_bytes: limit(4096)?,
        })
    }

    fn write_stage(directory: &Path, basename: &str) -> io::Result<()> {
        let path = directory.join(basename);
        fs::write(&path, b"incomplete fixture stage")?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }

    #[test]
    fn live_pins_age_and_staging_class_gate_reclamation() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let staging = root.join(".eqm/store/staging");
        let name = "stage-0011223344556677";
        let path = staging.join(name);
        write_stage(&staging, name)?;
        let mut input = tempfile::tempfile()?;
        input.write_all(b"live acquisition")?;
        let active = stage_evidence_object(&store, &input, limit(32)?)?;
        let mut work = request(
            ReclamationTarget::Staged(name),
            RetentionClass::TemporaryWork,
        )?;
        assert!(matches!(
            index.reclaim_eligible_artifact(&work),
            Err(ReclamationError::Lease(LeaseError::PublicationPin(_)))
        ));
        assert!(path.is_file());
        drop(active);
        work.now = "2020-01-01T00:00:00Z".parse()?;
        assert_eq!(
            index.reclaim_eligible_artifact(&work)?,
            ReclamationOutcome::TooYoung
        );
        assert!(path.is_file());
        work.now = "2036-01-01T00:00:00Z".parse()?;
        work.class = RetentionClass::Log;
        assert!(matches!(
            index.reclaim_eligible_artifact(&work),
            Err(ReclamationError::InvalidTarget)
        ));
        work.class = RetentionClass::TemporaryWork;
        let ReclamationOutcome::Reclaimed { marker } = index.reclaim_eligible_artifact(&work)?
        else {
            return Err("eligible staging payload was not reclaimed".into());
        };
        assert_eq!(fs::metadata(staging.join(marker))?.len(), 0);
        assert!(!path.exists());
        assert_eq!(
            index.reclaim_eligible_artifact(&work)?,
            ReclamationOutcome::Absent
        );
        Ok(())
    }

    #[test]
    fn archives_and_policy_preserve_originals_and_unused_index_history_is_reclaimed()
    -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let mut digests = Vec::new();
        for (i, bytes) in [
            b"archive".as_slice(),
            b"signed-original",
            b"unreferenced log",
        ]
        .into_iter()
        .enumerate()
        {
            let mut input = tempfile::tempfile()?;
            input.write_all(bytes)?;
            let staged = stage_evidence_object(&store, &input, limit(32)?)?;
            let installed = install_staged_evidence_object(&staged)?;
            let digest = installed.digest().as_digest();
            if i == 0 {
                assert!(index.retain_archive_original(
                    Sha256Digest::hash_content(b"archive-id"),
                    &installed
                )?);
            } else if i == 2 {
                // An old history entry with no remaining committed reference.
                index.index.connection.execute(
                    "INSERT INTO raw_objects VALUES (?1, ?2)",
                    rusqlite::params![digest.as_bytes(), i64::try_from(bytes.len())?],
                )?;
            }
            digests.push(digest);
        }
        let objects = root.join(".eqm/store/objects");
        assert_eq!(
            index.reclaim_eligible_artifact(&request(
                ReclamationTarget::Original(digests[0]),
                RetentionClass::Log
            )?)?,
            ReclamationOutcome::Referenced
        );
        assert_eq!(
            index.reclaim_eligible_artifact(&request(
                ReclamationTarget::Original(digests[1]),
                RetentionClass::SignedOriginal
            )?)?,
            ReclamationOutcome::PreservedClass
        );
        assert!(objects.join(digests[0].to_string()).is_file());
        assert!(objects.join(digests[1].to_string()).is_file());
        let mut eligible = request(ReclamationTarget::Original(digests[2]), RetentionClass::Log)?;
        eligible.max_original_bytes = limit(1)?;
        assert!(matches!(
            index.reclaim_eligible_artifact(&eligible),
            Err(ReclamationError::LimitExceeded)
        ));
        eligible.max_original_bytes = limit(32)?;
        let ReclamationOutcome::Reclaimed { marker } =
            index.reclaim_eligible_artifact(&eligible)?
        else {
            return Err("eligible original payload was not reclaimed".into());
        };
        assert_eq!(
            fs::metadata(root.join(".eqm/store/staging").join(marker))?.len(),
            0
        );
        assert!(!objects.join(digests[2].to_string()).exists());
        assert_eq!(
            reference_and_length(&index.index.connection, digests[2])?,
            (false, None)
        );
        assert!(index.is_archive_protected(digests[0])?);
        Ok(())
    }

    #[test]
    fn interrupted_reclamation_preserves_detached_bytes_and_never_republishes_them()
    -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let mut input = tempfile::tempfile()?;
        input.write_all(b"raw history")?;
        let staged = stage_evidence_object(&store, &input, limit(32)?)?;
        let installed = install_staged_evidence_object(&staged)?;
        let digest = installed.digest().as_digest();
        index.index.connection.execute(
            "INSERT INTO raw_objects VALUES (?1, 11)",
            [digest.as_bytes()],
        )?;
        drop(installed);
        drop(staged);
        let raw = request(ReclamationTarget::Original(digest), RetentionClass::Log)?;
        let staging = root.join(".eqm/store/staging");
        let result = index.reclaim_with(
            &raw,
            |_, _| Ok(()),
            |_| Err(io::Error::other("fixture before commit")),
        );
        let Err(ReclamationError::RecoveryRequired(detached)) = result else {
            return Err("raw detached recovery name was not reported".into());
        };
        assert_eq!(
            reference_and_length(&index.index.connection, digest)?,
            (false, Some(11))
        );
        assert!(
            !root
                .join(".eqm/store/objects")
                .join(digest.to_string())
                .exists()
        );
        assert_eq!(fs::read(staging.join(detached))?, b"raw history");

        let basename = "stage-1122334455667788";
        let original = staging.join(basename);
        write_stage(&staging, basename)?;
        let work = request(
            ReclamationTarget::Staged(basename),
            RetentionClass::TemporaryWork,
        )?;
        let result = index.reclaim_with(
            &work,
            |_, _| Ok(()),
            |_| {
                fs::write(&original, b"competing replacement")?;
                Err(io::Error::other("fixture interruption and replacement"))
            },
        );
        let Err(ReclamationError::RecoveryRequired(detached)) = result else {
            return Err("reclamation failed to report detached file".into());
        };
        assert_eq!(fs::read(original)?, b"competing replacement");
        assert_eq!(
            fs::read(staging.join(detached))?,
            b"incomplete fixture stage"
        );

        let second = "stage-8899aabbccddeeff";
        write_stage(&staging, second)?;
        let work = request(
            ReclamationTarget::Staged(second),
            RetentionClass::TemporaryWork,
        )?;
        let displaced = root.join("displaced-original");
        let result = index.reclaim_with(
            &work,
            |_, detached| {
                let path = staging.join(detached);
                fs::rename(&path, &displaced)?;
                fs::write(path, b"replacement before observation")
            },
            |_| Ok(()),
        );
        let Err(ReclamationError::RecoveryRequired(detached)) = result else {
            return Err("replacement on the detached name was not reported".into());
        };
        assert!(!staging.join(second).exists());
        assert_eq!(fs::read(displaced)?, b"incomplete fixture stage");
        assert_eq!(
            fs::read(staging.join(detached))?,
            b"replacement before observation"
        );
        Ok(())
    }

    #[test]
    fn descriptor_bound_reclaim_refuses_replacements_and_new_links_at_the_final_check()
    -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let _guard = crate::storage::StoreReclamationGuard::acquire(&store)?;
        let staging = root.join(".eqm/store/staging");
        let transfer = ReclamationMove {
            staging: store.staging(),
            detached: "reclaim-fixture".into(),
        };
        let selected = staging.join(&transfer.detached);
        write_stage(&staging, &transfer.detached)?;
        let state = statat(
            store.staging(),
            &transfer.detached,
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        let displaced = root.join("displaced-authorized-inode");
        let result = transfer.reclaim_payload(&state, || {
            fs::rename(&selected, &displaced)?;
            fs::write(&selected, b"competing file")
        });
        assert!(matches!(result, Err(ReclamationError::RecoveryRequired(_))));
        assert_eq!(fs::read(selected)?, b"competing file");
        assert_eq!(fs::read(displaced)?, b"incomplete fixture stage");

        let transfer = ReclamationMove {
            staging: store.staging(),
            detached: "reclaim-relink-fixture".into(),
        };
        let selected = staging.join(&transfer.detached);
        write_stage(&staging, &transfer.detached)?;
        let state = statat(
            store.staging(),
            &transfer.detached,
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        let linked = staging.join("stage-0011223344556677");
        let result = transfer.reclaim_payload(&state, || fs::hard_link(&selected, &linked));
        assert!(matches!(result, Err(ReclamationError::RecoveryRequired(_))));
        assert_eq!(fs::read(selected)?, b"incomplete fixture stage");
        assert_eq!(fs::read(linked)?, b"incomplete fixture stage");
        Ok(())
    }

    #[test]
    fn a_small_index_budget_refuses_reclamation_before_moving_any_file() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let mut input = tempfile::tempfile()?;
        input.write_all(b"eligible orphan")?;
        let staged = stage_evidence_object(&store, &input, limit(32)?)?;
        let installed = install_staged_evidence_object(&staged)?;
        let digest = installed.digest().as_digest();
        drop(installed);
        drop(staged);
        index.index.connection.execute_batch(
            "WITH RECURSIVE history(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM history WHERE i < 256)
             INSERT INTO main.raw_objects SELECT unhex(printf('%064x', i)), 1 FROM history;"
        )?;
        let mut work = request(ReclamationTarget::Original(digest), RetentionClass::Log)?;
        work.max_entries = limit(10)?;
        assert!(matches!(
            index.reclaim_eligible_artifact(&work),
            Err(ReclamationError::LimitExceeded)
        ));
        assert_eq!(
            fs::read(root.join(".eqm/store/objects").join(digest.to_string()))?,
            b"eligible orphan"
        );
        assert_eq!(fs::read_dir(root.join(".eqm/store/staging"))?.count(), 0);
        Ok(())
    }
}
