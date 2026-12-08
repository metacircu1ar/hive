//! Private ACP scratch outlives a daemon crash only until the next launcher sweep.
use crate::{
    error::{Error, Result},
    os, state,
};
use std::{
    fs::{self, File},
    io::ErrorKind,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};
use tempfile::TempDir;

const PREFIX: &str = "hive-acp-";
const SUFFIX_LEN: usize = 16;

pub(crate) struct Scratch {
    // TempDir removes the contents before the live owner's lock is released.
    directory: TempDir,
    _owner: File,
}

fn open_directory(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(Error::state_io_from)?;
    state::check_metadata(&file.metadata().map_err(Error::state_io_from)?, true)?;
    Ok(file)
}

impl Scratch {
    pub(crate) fn new(root: &Path) -> Result<Self> {
        // A sweeper cannot observe the new name before its directory is locked.
        Self::new_locked(root, state::Lock::index(&root.join("cache.lock"))?)
    }

    pub(crate) fn new_locked(root: &Path, _cache: state::Lock) -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix(PREFIX)
            .rand_bytes(SUFFIX_LEN)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(root)
            .map_err(Error::state_io_from)?;
        let owner = open_directory(directory.path())?;
        os::exclusive_lock(&owner, true).map_err(Error::state_io_from)?;
        Ok(Self {
            directory,
            _owner: owner,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        self.directory.path()
    }
}

pub(super) fn is_name(name: &str) -> bool {
    name.strip_prefix(PREFIX).is_some_and(|suffix| {
        suffix.len() == SUFFIX_LEN && suffix.bytes().all(|c| c.is_ascii_alphanumeric())
    })
}

// Called under the launcher's cache.lock. A live owner can drop its TempDir
// concurrently, so disappearance is also a successful cleanup.
pub(super) fn sweep(path: &Path) -> Result<()> {
    let owner = match open_directory(path) {
        Err(e) if e.io_kind() == Some(ErrorKind::NotFound) => return Ok(()),
        other => other?,
    };
    match os::exclusive_lock(&owner, true) {
        Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
        other => other.map_err(Error::state_io_from)?,
    }
    let named = match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        other => other.map_err(Error::state_io_from)?,
    };
    let held = owner.metadata().map_err(Error::state_io_from)?;
    if (named.dev(), named.ino()) != (held.dev(), held.ino()) {
        return Err(state::unsafe_state());
    }
    fs::remove_dir_all(path).map_err(Error::state_io_from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_preserves_live_directories_and_removes_orphaned_snapshots() {
        let root = tempfile::tempdir().unwrap();
        let live = Scratch::new(root.path()).unwrap();
        let stale = {
            let expired = Scratch::new(root.path()).unwrap();
            let stale = expired.directory.keep();
            fs::write(stale.join("read-snapshot"), "test").unwrap();
            stale
        };
        let unrelated = root.path().join("hive-acp-not-ours");
        fs::create_dir(&unrelated).unwrap();
        let _cache = state::Lock::index(&root.path().join("cache.lock")).unwrap();
        super::super::image::sweep_images(root.path(), None);
        assert!(!stale.exists());
        assert!(live.path().is_dir());
        assert!(unrelated.is_dir());
    }
}
