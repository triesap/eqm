use super::{StoreLocation, StoreRootError, StoreRoots};
use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
use rustix::io::Errno;
use rustix::process::geteuid;
use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn directory_error(error: Errno) -> StoreRootError {
    match error {
        Errno::NOTDIR | Errno::LOOP => StoreRootError::UnsafeDirectory,
        error => StoreRootError::Io(error.into()),
    }
}

fn check_absolute(path: &Path) -> Result<(), StoreRootError> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Normal(_) => normalized.push(component.as_os_str()),
            _ => return Err(StoreRootError::InvalidLocation),
        }
    }
    if path.is_absolute() && normalized.as_os_str() == path.as_os_str() {
        Ok(())
    } else {
        Err(StoreRootError::InvalidLocation)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct DirectoryIdentity(u64, u64);

impl From<&Metadata> for DirectoryIdentity {
    fn from(metadata: &Metadata) -> Self {
        Self(metadata.dev(), metadata.ino())
    }
}

struct DirectoryChain {
    opened: File,
    identity: DirectoryIdentity,
    parents: Vec<DirectoryIdentity>,
}

struct SelectedRoot {
    directory: File,
    parents: Vec<File>,
}

#[derive(Clone, Copy)]
pub(super) enum Access {
    Existing,
    Initialize,
}

impl Access {
    fn missing(self, parent: &File, name: &OsStr) -> Result<Option<File>, StoreRootError> {
        match self {
            Self::Existing => Ok(None),
            Self::Initialize => create_directory(parent, name).map(Some),
        }
    }
}

#[derive(Debug)]
pub(super) struct PublicationNamespace {
    path: PathBuf,
    protected: bool,
    parents: Vec<File>,
}

impl PublicationNamespace {
    pub(super) fn development_repository(&self) -> Option<&Path> {
        if self.protected {
            return None;
        }
        self.path.parent()?.parent()
    }

    pub(super) fn index_directory(&self) -> PathBuf {
        self.path.join("index")
    }

    pub(super) fn check(&self, store: &StoreRoots) -> Result<&[File], StoreRootError> {
        let current =
            open_chain(&self.path, self.protected).map_err(|_| StoreRootError::NamespaceChanged)?;
        if current.identity != DirectoryIdentity::from(&metadata(store.root())?)
            || current.parents.len() < self.parents.len()
        {
            return Err(StoreRootError::NamespaceChanged);
        }
        for (retained, actual) in self.parents.iter().zip(current.parents.iter().rev()) {
            if DirectoryIdentity::from(&metadata(retained)?) != *actual {
                return Err(StoreRootError::NamespaceChanged);
            }
        }
        for (name, retained) in [
            ("staging", store.staging()),
            ("objects", store.objects()),
            ("index", store.index()),
        ] {
            let opened =
                open_store_child(store.root(), name)?.ok_or(StoreRootError::NamespaceChanged)?;
            if DirectoryIdentity::from(&metadata(&opened)?)
                != DirectoryIdentity::from(&metadata(retained)?)
            {
                return Err(StoreRootError::NamespaceChanged);
            }
        }
        Ok(&self.parents)
    }
}

fn metadata(directory: &File) -> Result<Metadata, StoreRootError> {
    directory.metadata().map_err(StoreRootError::Io)
}

fn check_owner(metadata: &Metadata, may_be_system_owned: bool) -> Result<(), StoreRootError> {
    let uid = metadata.uid();
    if (uid == geteuid().as_raw() || (may_be_system_owned && uid == 0))
        && metadata.mode() & 0o022 == 0
    {
        Ok(())
    } else {
        Err(StoreRootError::UnsafeDirectory)
    }
}

fn check_private(directory: &File) -> Result<DirectoryIdentity, StoreRootError> {
    let props = metadata(directory)?;
    if props.uid() == geteuid().as_raw() && props.mode() & 0o777 == 0o700 {
        Ok(DirectoryIdentity::from(&props))
    } else {
        Err(StoreRootError::UnsafeDirectory)
    }
}

fn open_chain(path: &Path, protected: bool) -> Result<DirectoryChain, StoreRootError> {
    check_absolute(path)?;
    let mut opened =
        File::from(open("/", directory_flags(), Mode::empty()).map_err(directory_error)?);
    let mut props = metadata(&opened)?;
    let mut parents = Vec::new();
    if protected {
        check_owner(&props, true)?;
    }
    for component in path.components().skip(1) {
        parents.push(DirectoryIdentity::from(&props));
        opened = File::from(
            openat(
                &opened,
                component.as_os_str(),
                directory_flags(),
                Mode::empty(),
            )
            .map_err(directory_error)?,
        );
        props = metadata(&opened)?;
        if protected {
            check_owner(&props, true)?;
        }
    }
    Ok(DirectoryChain {
        opened,
        identity: DirectoryIdentity::from(&props),
        parents,
    })
}

fn open_optional(parent: &File, name: &OsStr) -> Result<Option<File>, StoreRootError> {
    match openat(parent, name, directory_flags(), Mode::empty()) {
        Ok(directory) => Ok(Some(File::from(directory))),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(directory_error(error)),
    }
}

fn require_current_directory(
    retained: &File,
    path: &Path,
    protected: bool,
) -> Result<(), StoreRootError> {
    let current = open_chain(path, protected).map_err(|_| StoreRootError::NamespaceChanged)?;
    if current.identity == DirectoryIdentity::from(&metadata(retained)?) {
        Ok(())
    } else {
        Err(StoreRootError::NamespaceChanged)
    }
}

fn create_directory(parent: &File, name: &OsStr) -> Result<File, StoreRootError> {
    match mkdirat(parent, name, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {
            // Validate the winning entry through the same retained parent.
            let directory = File::from(
                openat(parent, name, directory_flags(), Mode::empty()).map_err(directory_error)?,
            );
            check_private(&directory)?;
            Ok(directory)
        }
        Err(error) => Err(directory_error(error)),
    }
}

fn open_store_child(parent: &File, name: &str) -> Result<Option<File>, StoreRootError> {
    let child = open_optional(parent, OsStr::new(name))?;
    if let Some(directory) = &child {
        check_private(directory)?;
    }
    Ok(child)
}

pub(crate) fn create_verification_stage(
    repository: &Path,
    relative: &Path,
) -> Result<File, StoreRootError> {
    let parent = relative.parent().ok_or(StoreRootError::InvalidLocation)?;
    let name = relative
        .file_name()
        .ok_or(StoreRootError::InvalidLocation)?;
    let mut directory = open_chain(repository, false)?.opened;
    let mut path = repository.to_path_buf();
    for component in parent.components() {
        let Component::Normal(name) = component else {
            return Err(StoreRootError::InvalidLocation);
        };
        directory = match open_optional(&directory, name)? {
            Some(existing) => existing,
            None => {
                require_current_directory(&directory, &path, false)?;
                create_directory(&directory, name)?
            }
        };
        path.push(name);
    }
    require_current_directory(&directory, &path, false)?;
    let file = openat(
        &directory,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(directory_error)?;
    Ok(File::from(file))
}

fn protected_root(
    directory: &Path,
    candidate_repository: &Path,
    worker_writable_roots: &[&Path],
    worker_uid: u32,
    access: Access,
) -> Result<Option<SelectedRoot>, StoreRootError> {
    if worker_uid == 0 || worker_uid == geteuid().as_raw() {
        return Err(StoreRootError::UnseparatedWorker);
    }
    check_absolute(directory)?;
    let name = directory
        .file_name()
        .ok_or(StoreRootError::InvalidLocation)?;
    let parent_path = directory.parent().ok_or(StoreRootError::InvalidLocation)?;
    let parent = open_chain(parent_path, true)?;
    let existing = open_optional(&parent.opened, name)?;
    let existing_identity = existing
        .as_ref()
        .map(|root| metadata(root).map(|props| DirectoryIdentity::from(&props)))
        .transpose()?;
    let mut writable_directories = Vec::new();
    for writable in
        std::iter::once(candidate_repository).chain(worker_writable_roots.iter().copied())
    {
        let writable_directory = open_chain(writable, false)?;
        if directory.starts_with(writable)
            || writable.starts_with(directory)
            || writable_directory.identity == parent.identity
            || parent.parents.contains(&writable_directory.identity)
            || existing_identity.is_some_and(|root| {
                root == writable_directory.identity || writable_directory.parents.contains(&root)
            })
        {
            return Err(StoreRootError::CandidateWritable);
        }
        writable_directories.push(writable_directory);
    }
    let root = match existing {
        Some(root) => root,
        None => {
            require_current_directory(&parent.opened, parent_path, true)?;
            let Some(root) = access.missing(&parent.opened, name)? else {
                return Ok(None);
            };
            root
        }
    };
    let identity = check_private(&root)?;
    // A concurrent creator may have installed the destination after its
    // initial absence check. Compare the actual retained handle as well.
    if writable_directories
        .iter()
        .any(|writable| writable.identity == identity || writable.parents.contains(&identity))
    {
        return Err(StoreRootError::CandidateWritable);
    }
    Ok(Some(SelectedRoot {
        directory: root,
        parents: vec![parent.opened],
    }))
}

fn development_root(
    repository: &Path,
    access: Access,
) -> Result<Option<SelectedRoot>, StoreRootError> {
    let repository = open_chain(repository, false)?.opened;
    let name = OsStr::new(".eqm");
    let generated = match open_optional(&repository, name)? {
        Some(directory) => {
            check_owner(&metadata(&directory)?, false)?;
            directory
        }
        None => {
            let Some(directory) = access.missing(&repository, name)? else {
                return Ok(None);
            };
            directory
        }
    };
    let directory = match open_store_child(&generated, "store")? {
        Some(directory) => directory,
        None => {
            let Some(directory) = access.missing(&generated, OsStr::new("store"))? else {
                return Ok(None);
            };
            directory
        }
    };
    Ok(Some(SelectedRoot {
        directory,
        parents: vec![generated, repository],
    }))
}

pub(super) fn open_layout(
    location: StoreLocation<'_>,
    access: Access,
) -> Result<Option<StoreRoots>, StoreRootError> {
    match location {
        StoreLocation::Development { repository } => {
            let Some(root) = development_root(repository, access)? else {
                return Ok(None);
            };
            open_children(root, &repository.join(".eqm/store"), false, access)
        }
        StoreLocation::Protected {
            directory,
            candidate_repository,
            worker_writable_roots,
            worker_uid,
        } => {
            let Some(root) = protected_root(
                directory,
                candidate_repository,
                worker_writable_roots,
                worker_uid,
                access,
            )?
            else {
                return Ok(None);
            };
            open_children(root, directory, true, access)
        }
    }
}

fn open_children(
    selected: SelectedRoot,
    directory: &Path,
    protected: bool,
    access: Access,
) -> Result<Option<StoreRoots>, StoreRootError> {
    let root = selected.directory;
    require_current_directory(&root, directory, protected)?;
    // Inspect the entire existing layout before creating any missing child.
    let staging = open_store_child(&root, "staging")?;
    let objects = open_store_child(&root, "objects")?;
    let index = open_store_child(&root, "index")?;
    let finish = |child: Option<File>, name: &str| match child {
        Some(child) => Ok(Some(child)),
        None => {
            require_current_directory(&root, directory, protected)?;
            access.missing(&root, OsStr::new(name))
        }
    };
    let (Some(staging), Some(objects), Some(index)) = (
        finish(staging, "staging")?,
        finish(objects, "objects")?,
        finish(index, "index")?,
    ) else {
        return Err(StoreRootError::IncompleteLayout);
    };
    Ok(Some(StoreRoots {
        root,
        staging,
        objects,
        index,
        publication: PublicationNamespace {
            path: directory.to_path_buf(),
            protected,
            parents: selected.parents,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    use std::fs;

    #[test]
    fn moved_protected_store_is_rejected_before_creating_children() -> Result<(), Box<dyn Error>> {
        let executable = std::env::current_exe()?.canonicalize()?;
        let output = executable.parent().ok_or("test output directory")?;
        let fixture = tempfile::tempdir_in(output)?;
        let protected = fixture.path().join("protected");
        let candidate = fixture.path().join("candidate");
        fs::create_dir(&candidate)?;
        let worker_uid = if geteuid().as_raw() == 1 { 2 } else { 1 };
        let retained = protected_root(&protected, &candidate, &[], worker_uid, Access::Initialize)?
            .ok_or("initialized root")?;
        let moved = candidate.join("moved");
        fs::rename(&protected, &moved)?;
        fs::create_dir(&protected)?;
        assert!(matches!(
            open_children(retained, &protected, true, Access::Initialize),
            Err(StoreRootError::NamespaceChanged)
        ));
        assert!(fs::read_dir(moved)?.next().is_none());
        assert!(fs::read_dir(protected)?.next().is_none());
        Ok(())
    }
}
