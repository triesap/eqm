//! Explicit file output anchored to a verified native directory.

use super::{PreparedOutput, RenderError};
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, fstat, fsync, mkdirat, open, openat, renameat, statat,
    unlinkat,
};
use rustix::io::Errno;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Component, Path};

pub(super) fn hold(path: &Path) -> Result<File, RenderError> {
    open_directory(path)
}

pub(super) fn deliver(output: &PreparedOutput, bytes: &[u8]) -> Result<(), RenderError> {
    require_current_directory(&output.ancestor, &output.directory)?;
    let path = &output.path;
    let directory = path.parent().ok_or(RenderError::ReservedOutput)?;
    let name = path.file_name().ok_or(RenderError::ReservedOutput)?;
    let suffix = directory
        .strip_prefix(&output.ancestor)
        .map_err(io::Error::other)?;
    let parent = open_children(output.directory.try_clone()?, suffix.components(), true)?;
    require_current_directory(directory, &parent)?;
    let mut random = [0; 16];
    getrandom::fill(&mut random)
        .map_err(|_| io::Error::other("secure random source unavailable"))?;
    let stage = format!(".eqm-output-{:032x}", u128::from_ne_bytes(random));
    let fd = openat(
        &parent,
        stage.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(io::Error::from)?;
    let mut file = File::from(fd);
    let outcome = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        install(directory, &parent, &stage, name)
    })();
    if outcome.is_err() {
        let _ = unlinkat(&parent, stage.as_str(), AtFlags::empty());
    }
    outcome
}

fn open_directory(path: &Path) -> Result<File, RenderError> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(RenderError::ReservedOutput);
    }
    let directory = File::from(open("/", flags, Mode::empty()).map_err(io::Error::from)?);
    open_children(directory, components, false)
}

fn open_children<'a>(
    mut directory: File,
    components: impl Iterator<Item = Component<'a>>,
    create: bool,
) -> Result<File, RenderError> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for component in components {
        let Component::Normal(name) = component else {
            return Err(RenderError::ReservedOutput);
        };
        if name.eq_ignore_ascii_case(OsStr::new(".eqm")) {
            return Err(RenderError::ReservedOutput);
        }
        let child = match openat(&directory, name, flags, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                match mkdirat(&directory, name, Mode::from_bits_retain(0o755)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(io::Error::from(error).into()),
                }
                openat(&directory, name, flags, Mode::empty())
            }
            result => result,
        }
        .map_err(io::Error::from)?;
        directory = File::from(child);
    }
    Ok(directory)
}

fn require_current_directory(path: &Path, held: &File) -> Result<(), RenderError> {
    let current = open_directory(path)?;
    let current = fstat(current).map_err(io::Error::from)?;
    let held = fstat(held).map_err(io::Error::from)?;
    if (current.st_dev, current.st_ino) != (held.st_dev, held.st_ino) {
        return Err(RenderError::ReservedOutput);
    }
    Ok(())
}

fn install(directory: &Path, parent: &File, stage: &str, name: &OsStr) -> Result<(), RenderError> {
    require_current_directory(directory, parent)?;
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
            return Err(RenderError::SymlinkOutput);
        }
        Ok(_) | Err(Errno::NOENT) => {}
        Err(error) => return Err(io::Error::from(error).into()),
    }
    renameat(parent, stage, parent, name).map_err(io::Error::from)?;
    fsync(parent).map_err(io::Error::from)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_preflight_directory_cannot_receive_output()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().join("output");
        std::fs::create_dir(&directory)?;
        let output = super::super::prepare_explicit_output(&directory.join("report.json"))?;
        let original = fixture.path().join("original");
        std::fs::rename(&directory, &original)?;
        std::fs::create_dir(&directory)?;
        assert!(deliver(&output, b"fixture").is_err());
        assert!(std::fs::read_dir(&original)?.next().is_none());
        assert!(std::fs::read_dir(&directory)?.next().is_none());
        Ok(())
    }

    #[test]
    fn a_replaced_directory_cannot_receive_staged_output() -> Result<(), Box<dyn std::error::Error>>
    {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let directory = root.join("output");
        std::fs::create_dir(&directory)?;
        std::fs::write(directory.join("staged"), b"fixture")?;
        let retained = open_directory(&directory)?;
        let original = root.join("original");
        std::fs::rename(&directory, &original)?;
        std::fs::create_dir(&directory)?;
        assert!(install(&directory, &retained, "staged", OsStr::new("report.json")).is_err());
        assert_eq!(std::fs::read(original.join("staged"))?, b"fixture");
        assert!(!directory.join("report.json").exists());
        assert!(!original.join("report.json").exists());
        Ok(())
    }
}
