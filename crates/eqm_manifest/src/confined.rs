//! A bounded regular-file snapshot opened below a canonical root.

use std::error::Error;
use std::ffi::OsString;
use std::fmt::{self, Display, Formatter};
use std::io;
use std::path::{Path, PathBuf};

/// Existing aggregate byte ceiling used for local document batches.
pub const MAX_INGRESS_BATCH_BYTES: usize = 64 * 1024 * 1024;

/// Existing document-count ceiling used for local directory discovery.
pub const MAX_INGRESS_ENTRIES: usize = 10_000;

/// Trusted budgets for one repository discovery traversal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkspaceWalkLimits {
    /// Cumulative entries enumerated, including unselected names.
    pub entries: usize,
    /// Maximum nesting below the traversal start.
    pub depth: usize,
}

impl Default for WorkspaceWalkLimits {
    fn default() -> Self {
        Self {
            entries: MAX_INGRESS_ENTRIES,
            depth: 64,
        }
    }
}

/// Why a confined file could not be opened or read.
#[derive(Debug)]
pub enum ConfinedReadError {
    /// The root or relative name is not usable for confined lookup.
    InvalidPath,
    /// A path component is a symbolic link.
    Symlink,
    /// A path component has an unexpected filesystem type.
    WrongType,
    /// The snapshot's length exceeds its caller's budget.
    TooLarge,
    /// The directory has more entries than the caller may enumerate.
    TooManyEntries,
    /// The traversal exceeds its directory depth budget.
    TooDeep,
    /// The file or its location changed after it was opened.
    Changed,
    /// This build has no supported native handle implementation.
    UnsupportedHost,
    /// The filesystem operation failed.
    Io(io::Error),
}

impl Display for ConfinedReadError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath => f.write_str("invalid confined path"),
            Self::Symlink => f.write_str("symbolic link in confined path"),
            Self::WrongType => f.write_str("unexpected confined filesystem entry type"),
            Self::TooLarge => f.write_str("confined file exceeds its read budget"),
            Self::TooManyEntries => f.write_str("confined directory exceeds its entry limit"),
            Self::TooDeep => f.write_str("workspace discovery exceeds its depth budget"),
            Self::Changed => f.write_str("confined file changed after open"),
            Self::UnsupportedHost => f.write_str("native confined reads are unavailable"),
            Self::Io(error) => Display::fmt(error, f),
        }
    }
}

impl Error for ConfinedReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// A named regular file opened by walking directory handles without symlinks.
pub struct ConfinedFile {
    #[cfg(unix)]
    native: native::Opened,
}

impl ConfinedFile {
    /// Opens a regular file below an absolute canonical root without reading it.
    pub fn open(root: &Path, relative: &Path) -> Result<Self, ConfinedReadError> {
        #[cfg(unix)]
        {
            native::Opened::open(root, relative).map(|native| Self { native })
        }
        #[cfg(not(unix))]
        {
            let _ = (root, relative);
            Err(ConfinedReadError::UnsupportedHost)
        }
    }

    /// Returns whether the opened inode has an executable mode bit.
    #[must_use]
    pub fn is_executable(&self) -> bool {
        #[cfg(unix)]
        {
            self.native.is_executable()
        }
        #[cfg(not(unix))]
        false
    }

    /// Returns the file length observed on the originally opened handle.
    #[must_use]
    pub fn byte_len(&self) -> u64 {
        #[cfg(unix)]
        {
            self.native.byte_len()
        }
        #[cfg(not(unix))]
        0
    }

    /// Returns the kernel read-only flag for the opened file's mount.
    pub fn mount_is_read_only(&self) -> Result<bool, ConfinedReadError> {
        #[cfg(unix)]
        {
            native::mount_is_read_only(&self.native.file)
        }
        #[cfg(not(unix))]
        Err(ConfinedReadError::UnsupportedHost)
    }

    /// Returns POSIX mode, owner, and group from the opened snapshot.
    pub fn posix_identity(&self) -> Result<[u64; 3], ConfinedReadError> {
        #[cfg(unix)]
        {
            Ok(self.native.posix_identity())
        }
        #[cfg(not(unix))]
        Err(ConfinedReadError::UnsupportedHost)
    }

    /// Checks that the opened name refers to an already owned file descriptor.
    pub fn require_same_file(&self, owned: &std::fs::File) -> Result<(), ConfinedReadError> {
        #[cfg(unix)]
        {
            self.native.require_same_file(owned)
        }
        #[cfg(not(unix))]
        {
            let _ = owned;
            Err(ConfinedReadError::UnsupportedHost)
        }
    }

    /// Retires a staging entry under a unique name in its confined directory.
    /// Checks ownership before retirement and retains whatever the atomic move
    /// captured. An unexpected inode stays under the retirement name for recovery.
    pub fn retire_owned(self, owned: &std::fs::File) -> Result<(), ConfinedReadError> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            self.native.retire_owned(owned)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = owned;
            Err(ConfinedReadError::UnsupportedHost)
        }
    }

    /// Reads the exact observed length and verifies that the named file stayed fixed.
    /// The admitted length is debited even when the snapshot changes during reading.
    pub fn read(
        self,
        file_limit: usize,
        remaining_bytes: &mut usize,
    ) -> Result<Vec<u8>, ConfinedReadError> {
        #[cfg(unix)]
        {
            self.native.read(file_limit, remaining_bytes)
        }
        #[cfg(not(unix))]
        {
            let _ = (file_limit, remaining_bytes);
            Err(ConfinedReadError::UnsupportedHost)
        }
    }
}

/// Reads one file under a single inclusive byte ceiling.
pub fn read_confined(
    root: &Path,
    relative: &Path,
    limit: usize,
) -> Result<Vec<u8>, ConfinedReadError> {
    let mut remaining = limit;
    ConfinedFile::open(root, relative)?.read(limit, &mut remaining)
}

/// Lists names from one opened directory below a canonical root, without
/// following links or silently truncating the returned names.
pub fn list_confined(
    root: &Path,
    relative: &Path,
    limit: usize,
) -> Result<Vec<OsString>, ConfinedReadError> {
    #[cfg(unix)]
    {
        native::list(root, relative, limit)
    }
    #[cfg(not(unix))]
    {
        let _ = (root, relative, limit);
        Err(ConfinedReadError::UnsupportedHost)
    }
}

/// Enumerates non-directory names below a workspace without walking nested VCS
/// owners or generated output. Every enumerated directory entry is charged to
/// one shared counter, including entries that will not match source patterns.
pub(crate) fn workspace_entries(
    root: &Path,
    start: &Path,
    limits: WorkspaceWalkLimits,
) -> Result<Vec<(PathBuf, WorkspaceEntryKind)>, ConfinedReadError> {
    #[cfg(unix)]
    {
        native::workspace_entries(root, start, limits)
    }
    #[cfg(not(unix))]
    {
        let _ = (root, start, limits);
        Err(ConfinedReadError::UnsupportedHost)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorkspaceEntryKind {
    RegularFile,
    Symlink,
    Other,
}

/// Returns the kernel read-only flag of a canonical directory opened without links.
pub fn directory_mount_is_read_only(directory: &Path) -> Result<bool, ConfinedReadError> {
    #[cfg(unix)]
    {
        native::directory_mount_is_read_only(directory)
    }
    #[cfg(not(unix))]
    {
        let _ = directory;
        Err(ConfinedReadError::UnsupportedHost)
    }
}

/// Checks current effective-user write and search access without creating a file.
pub fn require_writable_directory(directory: &Path) -> Result<(), ConfinedReadError> {
    #[cfg(unix)]
    {
        native::require_writable_directory(directory)
    }
    #[cfg(not(unix))]
    {
        let _ = directory;
        Err(ConfinedReadError::UnsupportedHost)
    }
}

/// Returns POSIX mode, owner, and group from a no-follow directory handle.
pub fn directory_posix_identity(directory: &Path) -> Result<[u64; 3], ConfinedReadError> {
    #[cfg(unix)]
    {
        native::directory_posix_identity(directory)
    }
    #[cfg(not(unix))]
    {
        let _ = directory;
        Err(ConfinedReadError::UnsupportedHost)
    }
}

#[cfg(unix)]
mod native {
    use super::*;
    use rustix::fs::{Access, accessat};
    use rustix::fs::{
        AtFlags, Dir, FileType, Mode, OFlags, Stat, StatVfsMountFlags, fstat, fstatvfs, open,
        openat, statat,
    };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use rustix::fs::{RenameFlags, renameat_with};
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::fs::{self, File};
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Component, PathBuf};

    const DIRECTORY: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const INPUT: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK)
        .union(OFlags::NOCTTY)
        .union(OFlags::CLOEXEC);

    pub(super) struct Opened {
        path: PathBuf,
        pub(super) file: File,
        before: Stat,
    }

    pub(super) fn mount_is_read_only(file: &File) -> Result<bool, ConfinedReadError> {
        Ok(fstatvfs(file)
            .map_err(io_error)?
            .f_flag
            .contains(StatVfsMountFlags::RDONLY))
    }

    pub(super) fn directory_mount_is_read_only(
        directory: &Path,
    ) -> Result<bool, ConfinedReadError> {
        let handle = directory_handle(directory)?;
        if fs::canonicalize(directory).ok().as_deref() != Some(directory) {
            return Err(ConfinedReadError::InvalidPath);
        }
        mount_is_read_only(&handle)
    }

    pub(super) fn require_writable_directory(directory: &Path) -> Result<(), ConfinedReadError> {
        let handle = directory_handle(directory)?;
        if fs::canonicalize(directory).ok().as_deref() != Some(directory) {
            return Err(ConfinedReadError::InvalidPath);
        }
        accessat(
            &handle,
            ".",
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::EACCESS,
        )
        .map_err(io_error)
    }

    pub(super) fn directory_posix_identity(
        directory: &Path,
    ) -> Result<[u64; 3], ConfinedReadError> {
        let handle = directory_handle(directory)?;
        if fs::canonicalize(directory).ok().as_deref() != Some(directory) {
            return Err(ConfinedReadError::InvalidPath);
        }
        Ok(posix_identity(&fstat(handle).map_err(io_error)?))
    }

    fn posix_identity(metadata: &Stat) -> [u64; 3] {
        [
            u64::from(metadata.st_mode & 0o7777),
            u64::from(metadata.st_uid),
            u64::from(metadata.st_gid),
        ]
    }

    impl Opened {
        pub(super) fn open(root: &Path, relative: &Path) -> Result<Self, ConfinedReadError> {
            let path = checked_path(root, relative)?;
            let (parent, name) = parent_handle(&path)?;
            let named = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io_error)?;
            require_type(&named, FileType::RegularFile)?;
            let file =
                File::from(openat(&parent, name, INPUT, Mode::empty()).map_err(after_inspection)?);
            let before = fstat(&file).map_err(io_error)?;
            require_type(&before, FileType::RegularFile)?;
            if !same_snapshot(&before, &named)
                || fs::canonicalize(&path).ok().as_ref() != Some(&path)
            {
                return Err(ConfinedReadError::Changed);
            }
            Ok(Self { path, file, before })
        }

        pub(super) fn is_executable(&self) -> bool {
            self.before.st_mode & 0o111 != 0
        }

        pub(super) fn posix_identity(&self) -> [u64; 3] {
            posix_identity(&self.before)
        }

        pub(super) fn byte_len(&self) -> u64 {
            self.before.st_size as u64
        }

        pub(super) fn require_same_file(&self, owned: &File) -> Result<(), ConfinedReadError> {
            let pinned = fstat(owned).map_err(io_error)?;
            if (self.before.st_dev, self.before.st_ino) != (pinned.st_dev, pinned.st_ino) {
                return Err(ConfinedReadError::Changed);
            }
            Ok(())
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        pub(super) fn retire_owned(self, owned: &File) -> Result<(), ConfinedReadError> {
            self.require_same_file(owned)?;
            let (parent, name) = parent_handle(&self.path)?;
            let named =
                statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(after_inspection)?;
            if !same_snapshot(&self.before, &named) {
                return Err(ConfinedReadError::Changed);
            }
            retire_inspected_name(&parent, name, &self.before)
        }

        pub(super) fn read(
            self,
            file_limit: usize,
            remaining_bytes: &mut usize,
        ) -> Result<Vec<u8>, ConfinedReadError> {
            let length =
                usize::try_from(self.before.st_size).map_err(|_| ConfinedReadError::TooLarge)?;
            if length > file_limit.min(*remaining_bytes) {
                return Err(ConfinedReadError::TooLarge);
            }
            *remaining_bytes -= length;
            let mut bytes = vec![0; length];
            (&self.file).read_exact(&mut bytes).map_err(|error| {
                if error.kind() == io::ErrorKind::UnexpectedEof {
                    ConfinedReadError::Changed
                } else {
                    ConfinedReadError::Io(error)
                }
            })?;
            let after = fstat(&self.file).map_err(io_error)?;
            let (parent, name) =
                parent_handle(&self.path).map_err(|_| ConfinedReadError::Changed)?;
            let named = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|_| ConfinedReadError::Changed)?;
            if !same_snapshot(&after, &self.before)
                || !same_snapshot(&after, &named)
                || fs::canonicalize(&self.path).ok().as_ref() != Some(&self.path)
            {
                return Err(ConfinedReadError::Changed);
            }
            Ok(bytes)
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn retire_inspected_name(
        parent: &File,
        name: &OsStr,
        before: &Stat,
    ) -> Result<(), ConfinedReadError> {
        let marker = format!("retired-result-{:x}", before.st_ino);
        renameat_with(
            parent,
            name,
            parent,
            marker.as_str(),
            RenameFlags::NOREPLACE,
        )
        .map_err(after_inspection)?;
        let moved = statat(parent, marker.as_str(), AtFlags::SYMLINK_NOFOLLOW);
        if !moved.is_ok_and(|moved| {
            (moved.st_dev, moved.st_ino) == (before.st_dev, before.st_ino)
                && FileType::from_raw_mode(moved.st_mode) == FileType::RegularFile
        }) {
            return Err(ConfinedReadError::Changed);
        }
        Ok(())
    }

    pub(super) fn list(
        root: &Path,
        relative: &Path,
        limit: usize,
    ) -> Result<Vec<OsString>, ConfinedReadError> {
        let path = if relative.as_os_str().is_empty() && root.is_absolute() {
            root.to_path_buf()
        } else {
            checked_path(root, relative)?
        };
        let directory = directory_handle(&path)?;
        if fs::canonicalize(&path).ok().as_ref() != Some(&path) {
            return Err(ConfinedReadError::Changed);
        }
        let before = fstat(&directory).map_err(io_error)?;
        let mut names = Vec::new();
        for entry in Dir::read_from(&directory).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if names.len() == limit {
                return Err(ConfinedReadError::TooManyEntries);
            }
            names.push(OsStr::from_bytes(name).to_os_string());
        }
        let current = directory_handle(&path).map_err(|_| ConfinedReadError::Changed)?;
        if !same_snapshot(&before, &fstat(&current).map_err(io_error)?) {
            return Err(ConfinedReadError::Changed);
        }
        Ok(names)
    }

    pub(super) fn workspace_entries(
        root: &Path,
        start: &Path,
        limits: WorkspaceWalkLimits,
    ) -> Result<Vec<(PathBuf, WorkspaceEntryKind)>, ConfinedReadError> {
        let relative = start
            .strip_prefix(root)
            .map_err(|_| ConfinedReadError::InvalidPath)?;
        let start = if relative.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            checked_path(root, relative)?
        };
        let mut pending = vec![(start, 0_usize, None)];
        let mut files = Vec::new();
        let mut remaining = limits.entries;
        while let Some((path, depth, expected)) = pending.pop() {
            if depth > limits.depth {
                return Err(ConfinedReadError::TooDeep);
            }
            let directory = directory_handle(&path)?;
            let before = fstat(&directory).map_err(io_error)?;
            if expected
                .as_ref()
                .is_some_and(|expected| !same_snapshot(expected, &before))
            {
                return Err(ConfinedReadError::Changed);
            }
            if path != root && nested_owner_marker(&directory)? {
                check_directory_snapshot(&path, &before)?;
                continue;
            }
            for entry in Dir::read_from(&directory).map_err(io_error)? {
                let entry = entry.map_err(io_error)?;
                let name = entry.file_name().to_bytes();
                if matches!(name, b"." | b"..") {
                    continue;
                }
                remaining = remaining
                    .checked_sub(1)
                    .ok_or(ConfinedReadError::TooManyEntries)?;
                if matches!(name, b".git" | b".eqm") {
                    continue;
                }
                let name = OsStr::from_bytes(name);
                let stat = statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(after_inspection)?;
                let entry_path = path.join(name);
                let kind = match FileType::from_raw_mode(stat.st_mode) {
                    FileType::Directory => {
                        pending.push((
                            entry_path,
                            depth.checked_add(1).ok_or(ConfinedReadError::TooDeep)?,
                            Some(stat),
                        ));
                        continue;
                    }
                    FileType::RegularFile => WorkspaceEntryKind::RegularFile,
                    FileType::Symlink => WorkspaceEntryKind::Symlink,
                    _ => WorkspaceEntryKind::Other,
                };
                files.push((entry_path, kind));
            }
            check_directory_snapshot(&path, &before)?;
        }
        files.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        Ok(files)
    }

    fn check_directory_snapshot(path: &Path, before: &Stat) -> Result<(), ConfinedReadError> {
        let current = directory_handle(path).map_err(|_| ConfinedReadError::Changed)?;
        if !same_snapshot(before, &fstat(&current).map_err(io_error)?) {
            return Err(ConfinedReadError::Changed);
        }
        Ok(())
    }

    fn nested_owner_marker(directory: &File) -> Result<bool, ConfinedReadError> {
        let metadata = match statat(directory, ".git", AtFlags::SYMLINK_NOFOLLOW) {
            Ok(metadata) => metadata,
            Err(Errno::NOENT) => return Ok(false),
            Err(error) => return Err(io_error(error)),
        };
        match FileType::from_raw_mode(metadata.st_mode) {
            FileType::Directory => Ok(true),
            FileType::RegularFile => {
                const MARKER_LIMIT: u64 = 8 * 1024;
                let marker = File::from(
                    openat(directory, ".git", INPUT, Mode::empty()).map_err(after_inspection)?,
                );
                if !same_snapshot(&metadata, &fstat(&marker).map_err(io_error)?) {
                    return Err(ConfinedReadError::Changed);
                }
                let mut bytes = Vec::new();
                (&marker)
                    .take(MARKER_LIMIT + 1)
                    .read_to_end(&mut bytes)
                    .map_err(ConfinedReadError::Io)?;
                if bytes.len() as u64 > MARKER_LIMIT {
                    return Err(ConfinedReadError::TooLarge);
                }
                let named = statat(directory, ".git", AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(after_inspection)?;
                if !same_snapshot(&metadata, &named)
                    || !same_snapshot(&metadata, &fstat(&marker).map_err(io_error)?)
                {
                    return Err(ConfinedReadError::Changed);
                }
                let reference = std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|text| text.trim_end_matches(['\r', '\n']).strip_prefix("gitdir: "));
                if !reference
                    .is_some_and(|path| !path.is_empty() && !path.contains(['\0', '\r', '\n']))
                {
                    return Err(ConfinedReadError::WrongType);
                }
                Ok(true)
            }
            FileType::Symlink => Err(ConfinedReadError::Symlink),
            _ => Err(ConfinedReadError::WrongType),
        }
    }

    fn checked_path(root: &Path, relative: &Path) -> Result<PathBuf, ConfinedReadError> {
        if root.is_absolute()
            && relative.file_name().is_some()
            && relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            Ok(root.join(relative))
        } else {
            Err(ConfinedReadError::InvalidPath)
        }
    }

    fn parent_handle(path: &Path) -> Result<(File, &OsStr), ConfinedReadError> {
        let name = path.file_name().ok_or(ConfinedReadError::InvalidPath)?;
        let parent = path.parent().ok_or(ConfinedReadError::InvalidPath)?;
        Ok((directory_handle(parent)?, name))
    }

    fn directory_handle(path: &Path) -> Result<File, ConfinedReadError> {
        let mut parts = path.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(ConfinedReadError::InvalidPath);
        }
        let mut directory = File::from(open("/", DIRECTORY, Mode::empty()).map_err(io_error)?);
        for part in parts {
            let Component::Normal(name) = part else {
                return Err(ConfinedReadError::InvalidPath);
            };
            let named = statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io_error)?;
            require_type(&named, FileType::Directory)?;
            directory = open_inspected_directory(&directory, name, &named)?;
        }
        Ok(directory)
    }

    fn open_inspected_directory(
        parent: &File,
        name: &OsStr,
        named: &Stat,
    ) -> Result<File, ConfinedReadError> {
        let directory =
            File::from(openat(parent, name, DIRECTORY, Mode::empty()).map_err(after_inspection)?);
        let opened = fstat(&directory).map_err(io_error)?;
        if (named.st_dev, named.st_ino) != (opened.st_dev, opened.st_ino) {
            return Err(ConfinedReadError::Changed);
        }
        Ok(directory)
    }

    fn require_type(metadata: &Stat, required: FileType) -> Result<(), ConfinedReadError> {
        let kind = FileType::from_raw_mode(metadata.st_mode);
        if kind == required {
            Ok(())
        } else if kind == FileType::Symlink {
            Err(ConfinedReadError::Symlink)
        } else {
            Err(ConfinedReadError::WrongType)
        }
    }

    fn same_snapshot(left: &Stat, right: &Stat) -> bool {
        left.st_dev == right.st_dev
            && left.st_ino == right.st_ino
            && left.st_mode == right.st_mode
            && left.st_size == right.st_size
            && left.st_mtime == right.st_mtime
            && left.st_mtime_nsec == right.st_mtime_nsec
            && left.st_ctime == right.st_ctime
            && left.st_ctime_nsec == right.st_ctime_nsec
    }

    fn io_error(error: Errno) -> ConfinedReadError {
        if error == Errno::LOOP {
            ConfinedReadError::Symlink
        } else {
            ConfinedReadError::Io(error.into())
        }
    }

    fn after_inspection(error: Errno) -> ConfinedReadError {
        match error {
            Errno::NOENT | Errno::NOTDIR | Errno::LOOP => ConfinedReadError::Changed,
            _ => io_error(error),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        #[test]
        fn result_retirement_preserves_a_replacement_after_the_last_check()
        -> Result<(), Box<dyn Error>> {
            use std::io::Write as _;

            let temporary = tempfile::tempdir()?;
            let root = temporary.path().canonicalize()?;
            let name = OsStr::new("result.json");
            let parent = directory_handle(&root)?;
            let mut owned = File::create(root.join(name))?;
            owned.write_all(b"owned worker bytes")?;
            let before = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
            let retired = root.join(format!("retired-result-{:x}", before.st_ino));

            fs::rename(root.join(name), root.join("original-owned"))?;
            fs::write(root.join(name), b"foreign replacement")?;
            assert!(matches!(
                retire_inspected_name(&parent, name, &before),
                Err(ConfinedReadError::Changed)
            ));
            assert_eq!(fs::read(&retired)?, b"foreign replacement");
            assert_eq!(
                fs::read(root.join("original-owned"))?,
                b"owned worker bytes"
            );
            assert!(!root.join(name).exists());

            fs::rename(root.join("original-owned"), root.join(name))?;
            assert!(
                matches!(ConfinedFile::open(&root, Path::new(name))?.retire_owned(&owned), Err(ConfinedReadError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists)
            );
            assert_eq!(fs::read(&retired)?, b"foreign replacement");
            assert_eq!(fs::read(root.join(name))?, b"owned worker bytes");

            fs::rename(&retired, root.join("retained-foreign"))?;
            let hard_link = root.join("linked-result");
            fs::hard_link(root.join(name), &hard_link)?;
            ConfinedFile::open(&root, Path::new(name))?.retire_owned(&owned)?;
            assert!(!root.join(name).exists());
            assert_eq!(fs::read(retired)?, b"owned worker bytes");
            assert_eq!(fs::read(hard_link)?, b"owned worker bytes");
            assert_eq!(
                fs::read(root.join("retained-foreign"))?,
                b"foreign replacement"
            );
            Ok(())
        }

        #[test]
        fn confined_directory_removed_after_inspection_is_not_absence() -> Result<(), Box<dyn Error>>
        {
            let temporary = tempfile::tempdir()?;
            let root = temporary.path().canonicalize()?;
            fs::create_dir(root.join("entry"))?;
            let parent = directory_handle(&root)?;
            let name = OsStr::new("entry");
            let inspected = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
            fs::remove_dir(root.join(name))?;
            assert!(matches!(
                open_inspected_directory(&parent, name, &inspected),
                Err(ConfinedReadError::Changed)
            ));
            assert!(
                matches!(list(&root, Path::new(name), 1), Err(ConfinedReadError::Io(error)) if error.kind() == io::ErrorKind::NotFound)
            );
            Ok(())
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::unix::fs::symlink;

    #[test]
    fn refuses_symlink_ancestors_and_nonregular_inputs() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        fs::create_dir(root.join("actual"))?;
        fs::write(root.join("actual/item"), b"test")?;
        symlink(root.join("actual"), root.join("alias"))?;
        assert!(matches!(
            read_confined(&root, Path::new("alias/item"), 4),
            Err(ConfinedReadError::Symlink)
        ));
        assert!(matches!(
            read_confined(&root, Path::new("actual"), 4),
            Err(ConfinedReadError::WrongType)
        ));
        let fifo = std::process::Command::new("mkfifo")
            .arg(root.join("pipe"))
            .status()?;
        assert!(fifo.success());
        assert!(matches!(
            read_confined(&root, Path::new("pipe"), 4),
            Err(ConfinedReadError::WrongType)
        ));
        assert!(matches!(
            read_confined(Path::new("/dev"), Path::new("null"), 4),
            Err(ConfinedReadError::WrongType)
        ));
        assert!(matches!(
            read_confined(&root, Path::new("../item"), 4),
            Err(ConfinedReadError::InvalidPath)
        ));
        assert_eq!(read_confined(&root, Path::new("actual/item"), 4)?, b"test");
        Ok(())
    }

    #[test]
    fn refuses_oversized_files_before_spending_the_read_budget() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let path = Path::new("large");
        File::create(root.join(path))?.set_len(1024 * 1024 * 1024)?;
        let mut budget = 64;
        assert!(matches!(
            ConfinedFile::open(&root, path)?.read(32, &mut budget),
            Err(ConfinedReadError::TooLarge)
        ));
        assert_eq!(budget, 64);
        Ok(())
    }

    #[test]
    fn confines_directory_discovery_and_aggregate_reads() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        fs::create_dir(root.join("real"))?;
        for (name, body) in [("first", b"some"), ("second", b"else")] {
            fs::write(root.join("real").join(name), body)?;
        }
        symlink(root.join("real"), root.join("alias"))?;
        assert!(matches!(
            list_confined(&root, Path::new("alias/subdirectory"), 2),
            Err(ConfinedReadError::Symlink)
        ));
        assert!(
            matches!(list_confined(&root, Path::new("missing"), 2), Err(ConfinedReadError::Io(error)) if error.kind() == io::ErrorKind::NotFound)
        );
        assert!(matches!(
            list_confined(&root, Path::new("real"), 1),
            Err(ConfinedReadError::TooManyEntries)
        ));
        let mut names = list_confined(&root, Path::new("real"), 2)?;
        names.sort_unstable();
        assert_eq!(names, [OsString::from("first"), OsString::from("second")]);

        let mut budget = 6;
        assert_eq!(
            ConfinedFile::open(&root, Path::new("real/first"))?.read(4, &mut budget)?,
            b"some"
        );
        assert!(matches!(
            ConfinedFile::open(&root, Path::new("real/second"))?.read(4, &mut budget),
            Err(ConfinedReadError::TooLarge)
        ));
        assert_eq!(budget, 2);
        Ok(())
    }

    #[test]
    fn refuses_replaced_location_and_growth_on_an_open_handle() -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let path = Path::new("parent/file");
        fs::create_dir(root.join("parent"))?;
        fs::write(root.join(path), b"some")?;
        let original = ConfinedFile::open(&root, path)?;
        fs::rename(root.join("parent"), root.join("parked"))?;
        fs::create_dir(root.join("parent"))?;
        fs::write(root.join(path), b"else")?;
        assert!(matches!(
            original.read(4, &mut 4),
            Err(ConfinedReadError::Changed)
        ));

        let original = ConfinedFile::open(&root, path)?;
        let mut file = fs::OpenOptions::new().append(true).open(root.join(path))?;
        file.write_all(b"!")?;
        let mut budget = 4;
        assert!(matches!(
            original.read(4, &mut budget),
            Err(ConfinedReadError::Changed)
        ));
        assert_eq!(budget, 0);
        Ok(())
    }
}
